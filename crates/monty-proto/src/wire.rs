//! Borrowed protobuf encoding and incremental decoding of the value arena.
//!
//! Codegen maps `monty.v1.Arena` to [`WireArena`] via `extern_path`:
//! - **encode** writes borrowed [`MontyNode`]s without an intermediate arena or clones;
//! - **decode** parses one generated [`pb::MontyNode`], validates its completed
//!   payload, and converts it before appending to the domain arena. Strings and
//!   bytes move without copying. Extern-mapped containers decode references directly
//!   into domain buffers, so conversion does not allocate a second reference vector.
//!
//! Protobuf field merging stays in prost, including duplicate message kinds.
//! Arena index invariants are checked once, by [`WireArena::into_graph`]. The
//! flat layout avoids value-depth-dependent recursion in either direction.
//!
//! Generated payloads and domain conversions share one cumulative frame budget,
//! charged before allocation. Node references also carry an allowance for host
//! container storage; growing a buffer pays for the full replacement allocation.
//!
//! `tests/differential.rs` checks byte compatibility and duplicate-field merging
//! against a fully generated oracle compiled from the same schema.
//!
//! Encoding leaf arms whose wire form is a `Display` rendering (`MontyType`,
//! builtin functions, exception type names) allocates the rendered string in
//! both `encoded_len` and `encode_raw`; those arms are rare in real payloads
//! and the strings are tiny.

mod references;

use std::{
    fmt::Display,
    io::{Cursor, Write},
    ops::RangeInclusive,
};

use monty_types::{
    BuiltinsFunctions, CallArgs, MAX_TIMEZONE_OFFSET_SECONDS, MIN_TIMEZONE_OFFSET_SECONDS, MontyComplex, MontyDate,
    MontyDateTime, MontyFileHandle, MontyTime, MontyTimeDelta, MontyTimeZone, MontyType, MontyUuid, SourceRange,
    unstable::{self, ClassEq, ClassHash, ClassTypeNode, GraphError, MontyGraph, MontyNode, NodeId},
};
use num_bigint::{BigInt, Sign};
use prost::{
    DecodeError, Message,
    bytes::{Buf, BufMut},
    encoding::{
        DecodeContext, WireType, check_wire_type, decode_key, decode_varint, decode_varint as decode_raw_varint,
        encode_key, encode_varint, encoded_len_varint, key_len, skip_field,
    },
};
pub use references::{WireIndexes, WireNamedTuple, WireNodePairs};

use crate::{
    BudgetVec,
    budgeted_prost::encoding,
    convert::{ProtoConvertError, exc_type_from_wire},
    decode_budget::{self, error},
    pb::{self, monty_node::Kind},
    traceparent::Traceparent,
};

/// The wire form of a [`MontyGraph`]: what the `monty.v1.Arena` proto message
/// decodes into and encodes from.
///
/// Decoding only collects nodes; [`Self::into_graph`] checks the arena
/// invariants (every child index lower than its holder, class instances
/// pointing at class nodes) once the whole message has arrived, since prost
/// has no end-of-message hook. Senders build it from a validated graph via `From`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WireArena(pub BudgetVec<MontyNode>);

impl WireArena {
    /// Wraps a graph for sending. Equivalent to `From`, named for call sites
    /// where `.into()` would be unclear.
    #[must_use]
    pub fn new(graph: MontyGraph) -> Self {
        Self(graph.into_nodes().into())
    }

    /// Validates the decoded nodes into a graph.
    pub fn into_graph(self) -> Result<MontyGraph, ProtoConvertError> {
        MontyGraph::from_nodes(self.0.into_inner()).map_err(|err| graph_error(&err))
    }
}

impl From<MontyGraph> for WireArena {
    fn from(graph: MontyGraph) -> Self {
        Self::new(graph)
    }
}

/// Smallest reservation the decoder makes when a vector starts growing.
const MIN_VEC_CAPACITY: usize = 4;

/// Fewest wire bytes one node occupies (entry key, length, kind key, empty
/// `Unit` payload); caps how many nodes a `node_count` hint may reserve.
const MIN_NODE_WIRE_BYTES: usize = 4;

impl Message for WireArena {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        encode_uint32(1, arena_len_u32(self.0.len()), buf);
        for node in &self.0 {
            encoding::message::encode(2, &NodeRef(node), buf);
        }
    }

    fn encoded_len(&self) -> usize {
        uint32_len(1, arena_len_u32(self.0.len()))
            + self
                .0
                .iter()
                .map(|node| encoding::message::encoded_len(2, &NodeRef(node)))
                .sum::<usize>()
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        match tag {
            1 => {
                let mut hint = 0u32;
                encoding::uint32::merge(wire_type, &mut hint, buf, ctx)?;
                // capped by the bytes left in the message and charged before
                // reserving, so a false hint cannot exceed this frame's budget
                if self.0.capacity() == 0 {
                    let reserve = (hint as usize).min(buf.remaining() / MIN_NODE_WIRE_BYTES);
                    self.0.try_reserve_capacity(reserve)?;
                }
                Ok(())
            }
            2 => self.merge_node(wire_type, buf, ctx),
            _ => skip_field(wire_type, tag, buf, ctx),
        }
    }

    /// Releases the arena's storage without refunding its allocation charge.
    fn clear(&mut self) {
        self.0 = BudgetVec::new();
    }
}

impl WireArena {
    /// Decodes one `Arena.nodes` entry directly from a contiguous slice when available,
    /// avoiding the intermediate `pb::MontyNode` allocation and two-step enum conversion.
    fn merge_node(&mut self, wire_type: WireType, buf: &mut impl Buf, ctx: DecodeContext) -> Result<(), DecodeError> {
        check_wire_type(WireType::LengthDelimited, wire_type)?;
        let (header_len, len) = {
            let chunk = buf.chunk();
            if let [b0, ..] = chunk
                && *b0 < 0x80
            {
                (1usize, usize::from(*b0))
            } else if let Some((header_len, len)) = try_decode_varint_prefix(chunk)? {
                if len > buf.remaining().saturating_sub(header_len) as u64 {
                    return Err(error("buffer underflow"));
                }
                let len = usize::try_from(len).map_err(|_| error("buffer underflow"))?;
                return self.merge_node_body(header_len, len, buf, ctx);
            } else {
                // Multi-byte varint spans a `Buf` chunk boundary (or buffer ended early).
                let len = decode_raw_varint(buf)?;
                if len > buf.remaining() as u64 {
                    return Err(error("buffer underflow"));
                }
                let len = usize::try_from(len).map_err(|_| error("buffer underflow"))?;
                if buf.chunk().len() >= len {
                    let res = decode_node_into(&buf.chunk()[..len], &ctx, &mut self.0);
                    buf.advance(len);
                    return res;
                }
                decode_budget::charge(len)?;
                let mut raw = Vec::new();
                raw.try_reserve_exact(len).map_err(|_| decode_budget::exhausted())?;
                let mut rem = len;
                while rem > 0 {
                    let part = buf.chunk();
                    let take = rem.min(part.len());
                    raw.extend_from_slice(&part[..take]);
                    buf.advance(take);
                    rem -= take;
                }
                let node = node_from_proto(pb::MontyNode::decode(raw.as_slice())?)?;
                return push_node(&mut self.0, node);
            }
        };
        self.merge_node_body(header_len, len, buf, ctx)
    }

    #[inline]
    fn merge_node_body(
        &mut self,
        header_len: usize,
        len: usize,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        let total = header_len.checked_add(len).ok_or_else(|| error("buffer underflow"))?;
        if buf.chunk().len() >= total {
            let res = decode_node_into(&buf.chunk()[header_len..total], &ctx, &mut self.0);
            buf.advance(total);
            res
        } else if buf.remaining() >= total {
            let node = node_from_proto(merge_message(WireType::LengthDelimited, buf, ctx)?)?;
            push_node(&mut self.0, node)
        } else {
            Err(error("buffer underflow"))
        }
    }
}

/// Wire form of `monty.v1.FunctionCall`: the call's argument arena plus the
/// ids of its positional and keyword arguments.
///
/// Installed with `prost_build::extern_path`, so generated `WorkerEvent`
/// decoding still handles the envelope while this payload keeps the argument
/// vectors as bare ids and uses `WireArena`'s incremental node decoding.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WireFunctionCall {
    /// Name of the external function the sandbox is calling.
    pub function_name: String,
    /// The arena `args` and `kwargs` index.
    pub values: WireArena,
    /// Positional arguments, in order.
    pub args: BudgetVec<NodeId>,
    /// Keyword arguments as `(key, value)` ids, preserving wire order.
    pub kwargs: BudgetVec<(NodeId, NodeId)>,
    /// Worker-assigned call id used by the matching resume request.
    pub call_id: u32,
    /// Uuid of the routed receiver (a host-backed instance, or a class type
    /// for `__call__`/classmethod calls); `None` for plain external function
    /// calls. The receiver is never included in `args`.
    pub object_id: Option<MontyUuid>,
    /// The worker accepts an eagerly settled coroutine via `ResumeFutures`.
    pub allow_eager_await: bool,
    /// Where the call expression is in the source; `None` for a frame from a
    /// worker that predates the field.
    pub position: Option<SourceRange>,
    /// The sender's span for a streamed call; a malformed value decodes as `None`.
    pub traceparent: Option<Traceparent>,
}

impl WireFunctionCall {
    /// Splits `args` into its arena and the id vectors the wire carries.
    #[must_use]
    pub fn new(
        function_name: String,
        args: CallArgs,
        call_id: u32,
        object_id: Option<MontyUuid>,
        allow_eager_await: bool,
        position: SourceRange,
    ) -> Self {
        let (graph, args, kwargs) = unstable::into_call_args_parts(args);
        Self {
            function_name,
            values: WireArena::new(graph),
            args: args.into(),
            kwargs: kwargs.into(),
            call_id,
            object_id,
            allow_eager_await,
            position: Some(position),
            traceparent: None,
        }
    }

    /// Validates the decoded arena and argument ids into [`CallArgs`].
    pub fn into_call_args(self) -> Result<CallArgs, ProtoConvertError> {
        unstable::call_args_from_parts(
            self.values.into_graph()?,
            self.args.into_inner(),
            self.kwargs.into_inner(),
        )
        .map_err(|err| graph_error(&err))
    }
}

impl Message for WireFunctionCall {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        encode_str(1, &self.function_name, buf);
        encode_packed_ids(2, &self.args, buf);
        encode_node_pairs(3, &self.kwargs, buf);
        encode_uint32(4, self.call_id, buf);
        if let Some(id) = &self.object_id {
            encoding::message::encode(5, &uuid_to_pb(id), buf);
        }
        if self.allow_eager_await {
            encoding::bool::encode(6, &true, buf);
        }
        encoding::message::encode(7, &self.values, buf);
        if let Some(position) = &self.position {
            encode_source_range(8, position, buf);
        }
        if let Some(traceparent) = &self.traceparent {
            encode_str(9, traceparent.as_str(), buf);
        }
    }

    fn encoded_len(&self) -> usize {
        str_len(1, &self.function_name)
            + packed_ids_len(2, &self.args)
            + node_pairs_len(3, &self.kwargs)
            + uint32_len(4, self.call_id)
            + self
                .object_id
                .as_ref()
                .map_or(0, |id| encoding::message::encoded_len(5, &uuid_to_pb(id)))
            + if self.allow_eager_await {
                encoding::bool::encoded_len(6, &true)
            } else {
                0
            }
            + encoding::message::encoded_len(7, &self.values)
            + self
                .position
                .as_ref()
                .map_or(0, |position| submessage_len(8, source_range_len(position)))
            + self
                .traceparent
                .as_ref()
                .map_or(0, |traceparent| str_len(9, traceparent.as_str()))
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        match tag {
            1 => encoding::string::merge(wire_type, &mut self.function_name, buf, ctx),
            2 => merge_ids(wire_type, buf, ctx, &mut self.args),
            3 => {
                let pair: pb::NodePair = merge_message(wire_type, buf, ctx)?;
                push_charged(&mut self.kwargs, (NodeId(pair.key), NodeId(pair.value)))
            }
            4 => encoding::uint32::merge(wire_type, &mut self.call_id, buf, ctx),
            5 => {
                let mut uuid = pb::Uuid::default();
                encoding::message::merge(wire_type, &mut uuid, buf, ctx)?;
                self.object_id = Some(pb_uuid_to_monty(&uuid, "FunctionCall.object_id")?);
                Ok(())
            }
            6 => encoding::bool::merge(wire_type, &mut self.allow_eager_await, buf, ctx),
            7 => encoding::message::merge(wire_type, &mut self.values, buf, ctx),
            8 => {
                // a singular message field repeated on the wire merges, as in
                // prost's generated decoder; the held value moves rather than
                // clones, so repeats cost their own bytes and not the filename's
                let mut position = self
                    .position
                    .take()
                    .map_or_else(pb::SourceRange::default, pb::SourceRange::from);
                encoding::message::merge(wire_type, &mut position, buf, ctx)?;
                self.position = Some(SourceRange::from(position));
                Ok(())
            }
            9 => {
                // advisory context from an untrusted peer: a malformed value is dropped
                let mut traceparent = String::new();
                encoding::string::merge(wire_type, &mut traceparent, buf, ctx)?;
                self.traceparent = Traceparent::parse(&traceparent);
                Ok(())
            }
            _ => skip_field(wire_type, tag, buf, ctx),
        }
    }

    fn clear(&mut self) {
        self.function_name.clear();
        self.values.clear();
        self.args = BudgetVec::new();
        self.kwargs = BudgetVec::new();
        self.call_id = 0;
        self.object_id = None;
        self.allow_eager_await = false;
        self.position = None;
        self.traceparent = None;
    }
}

/// Maps an arena invariant failure onto the conversion error hosts see.
pub(crate) fn graph_error(err: &GraphError) -> ProtoConvertError {
    ProtoConvertError::InvalidValue {
        field: "Arena",
        reason: err.to_string(),
    }
}

/// Field numbers of the `MontyNode.kind` oneof — must match
/// `proto/monty/v1/monty.proto` exactly (the differential oracle test catches drift).
mod tag {
    pub const ELLIPSIS: u32 = 1;
    pub const NONE: u32 = 2;
    pub const NOT_IMPLEMENTED: u32 = 3;
    pub const BOOLEAN: u32 = 4;
    pub const INT: u32 = 5;
    pub const BIGINT: u32 = 6;
    pub const FLOAT: u32 = 7;
    pub const STR: u32 = 8;
    pub const BYTES: u32 = 9;
    // 10 is `Uuid uuid`, declared in the schema but not yet implemented
    // (monty has no uuid module); node conversion rejects it.
    pub const LIST: u32 = 11;
    pub const TUPLE: u32 = 12;
    pub const NAMED_TUPLE: u32 = 13;
    pub const DICT: u32 = 14;
    pub const SET: u32 = 15;
    pub const FROZEN_SET: u32 = 16;
    pub const DATE: u32 = 17;
    pub const TIME: u32 = 18;
    pub const DATETIME: u32 = 19;
    pub const TIMEDELTA: u32 = 20;
    pub const TIMEZONE: u32 = 21;
    pub const EXCEPTION: u32 = 22;
    pub const TYPE: u32 = 23;
    pub const CLASS_INSTANCE: u32 = 24;
    pub const FUNCTION: u32 = 25;
    pub const BUILTIN_FUNCTION: u32 = 26;
    pub const PATH: u32 = 27;
    pub const FILE_HANDLE: u32 = 28;
    pub const REPR: u32 = 29;
    pub const CYCLE: u32 = 30;
    pub const COMPLEX: u32 = 31;
    pub const MODULE: u32 = 32;
    pub const DECIMAL: u32 = 33;
}

// ============================================================================
// Encoding
// ============================================================================

/// A borrowed node as one `MontyNode` message, so the arena can encode each
/// entry through prost's length-delimited helpers without cloning.
#[derive(Debug)]
struct NodeRef<'a>(&'a MontyNode);

impl Message for NodeRef<'_> {
    fn encode_raw(&self, buf: &mut impl BufMut) {
        encode_node(self.0, buf);
    }

    fn encoded_len(&self) -> usize {
        node_len(self.0)
    }

    fn merge_field(
        &mut self,
        _tag: u32,
        _wire_type: WireType,
        _buf: &mut impl Buf,
        _ctx: DecodeContext,
    ) -> Result<(), DecodeError> {
        unreachable!("NodeRef is encode-only")
    }

    fn clear(&mut self) {
        unreachable!("NodeRef is encode-only")
    }
}

/// The `uint32 node_count` hint; an arena cannot outgrow `u32` ids.
fn arena_len_u32(len: usize) -> u32 {
    u32::try_from(len).expect("arena exceeds u32::MAX nodes")
}

/// Writes `node` as one `MontyNode.kind` oneof field. Oneof fields always
/// encode, even when the payload is a protobuf default (matching prost).
///
/// Each sub-message arm writes `encode_message_key(tag, <body len>, ...)` then
/// the body; the matching `*_len` and [`node_len`] arms must compute the same
/// length, or the frame corrupts (guarded by `tests/differential.rs`).
fn encode_node(node: &MontyNode, buf: &mut impl BufMut) {
    match node {
        MontyNode::Ellipsis => encoding::message::encode(tag::ELLIPSIS, &pb::Unit {}, buf),
        MontyNode::NotImplemented => encoding::message::encode(tag::NOT_IMPLEMENTED, &pb::Unit {}, buf),
        MontyNode::None => encoding::message::encode(tag::NONE, &pb::Unit {}, buf),
        MontyNode::Bool(b) => encoding::bool::encode(tag::BOOLEAN, b, buf),
        MontyNode::Int(i) => encoding::sint64::encode(tag::INT, i, buf),
        MontyNode::BigInt(bi) => encoding::message::encode(tag::BIGINT, &bigint_to_proto(bi), buf),
        MontyNode::Float(f) => encoding::double::encode(tag::FLOAT, f, buf),
        MontyNode::Complex(c) => encoding::message::encode(tag::COMPLEX, &complex_to_proto(c), buf),
        MontyNode::String(s) => encoding::string::encode(tag::STR, s, buf),
        MontyNode::Bytes(b) => encoding::bytes::encode(tag::BYTES, b, buf),
        MontyNode::List(ids) => encode_indexes(tag::LIST, ids, buf),
        MontyNode::Tuple(ids) => encode_indexes(tag::TUPLE, ids, buf),
        MontyNode::NamedTuple {
            type_name,
            field_names,
            values,
        } => {
            encode_message_key(tag::NAMED_TUPLE, named_tuple_len(type_name, field_names, values), buf);
            encode_str(1, type_name, buf);
            encode_repeated_str(2, field_names, buf);
            encode_packed_ids(3, values, buf);
        }
        MontyNode::Dict(pairs) => {
            encode_message_key(tag::DICT, node_pairs_len(1, pairs), buf);
            encode_node_pairs(1, pairs, buf);
        }
        MontyNode::Set(ids) => encode_indexes(tag::SET, ids, buf),
        MontyNode::FrozenSet(ids) => encode_indexes(tag::FROZEN_SET, ids, buf),
        MontyNode::Date(d) => encoding::message::encode(tag::DATE, &date_to_proto(d), buf),
        MontyNode::DateTime(dt) => {
            encode_message_key(tag::DATETIME, datetime_len(dt), buf);
            encode_datetime(dt, buf);
        }
        MontyNode::Time(t) => {
            encode_message_key(tag::TIME, time_len(t), buf);
            encode_time(t, buf);
        }
        MontyNode::TimeDelta(td) => encoding::message::encode(tag::TIMEDELTA, &timedelta_to_proto(td), buf),
        MontyNode::TimeZone(tz) => {
            encode_message_key(tag::TIMEZONE, timezone_len(tz), buf);
            encode_int32(1, tz.offset_seconds, buf);
            encode_opt_str(2, tz.name.as_deref(), buf);
        }
        MontyNode::Exception { exc_type, arg } => {
            let name = exc_type.to_string();
            encode_message_key(tag::EXCEPTION, str_len(1, &name) + opt_str_len(2, arg.as_deref()), buf);
            encode_str(1, &name, buf);
            encode_opt_str(2, arg.as_deref(), buf);
        }
        MontyNode::Type(t) => encoding::message::encode(tag::TYPE, &builtin_type_to_pb(*t), buf),
        MontyNode::ClassType(class) => {
            encode_message_key(tag::TYPE, class_type_len(class), buf);
            encode_class_type(class, buf);
        }
        MontyNode::ClassInstance {
            class_type,
            instance_id,
            attrs,
        } => {
            let id = uuid_to_pb(instance_id);
            encode_message_key(tag::CLASS_INSTANCE, class_instance_len(*class_type, &id, attrs), buf);
            encode_uint32(1, class_type.0, buf);
            // instance_id and attrs are message fields, so they encode even
            // when empty (message presence, matching prost)
            encoding::message::encode(2, &id, buf);
            encode_message_key(3, node_pairs_len(1, attrs), buf);
            encode_node_pairs(1, attrs, buf);
        }
        MontyNode::Module { name, id, attrs } => {
            let id = uuid_to_pb(id);
            encode_message_key(tag::MODULE, module_len(name, &id, attrs), buf);
            encode_str(1, name, buf);
            encoding::message::encode(2, &id, buf);
            encode_message_key(3, node_pairs_len(1, attrs), buf);
            encode_node_pairs(1, attrs, buf);
        }
        MontyNode::BuiltinFunction(bf) => encoding::string::encode(tag::BUILTIN_FUNCTION, &bf.to_string(), buf),
        MontyNode::Path(p) => encoding::string::encode(tag::PATH, p, buf),
        MontyNode::Decimal(d) => encoding::string::encode(tag::DECIMAL, d, buf),
        MontyNode::FileHandle(fh) => {
            encode_message_key(tag::FILE_HANDLE, file_handle_len(fh), buf);
            encode_str(1, &fh.path, buf);
            encode_str(2, fh.mode.as_str(), buf);
            encode_uint64(3, fh.position, buf);
        }
        MontyNode::Function {
            name,
            docstring,
            is_async,
        } => {
            encode_message_key(tag::FUNCTION, function_len(name, docstring.as_deref(), *is_async), buf);
            encode_str(1, name, buf);
            encode_opt_str(2, docstring.as_deref(), buf);
            if *is_async {
                encoding::bool::encode(3, &true, buf);
            }
        }
        MontyNode::Repr(r) => encoding::string::encode(tag::REPR, r, buf),
        MontyNode::Cycle(placeholder) => encoding::string::encode(tag::CYCLE, placeholder, buf),
    }
}

/// Length of `node` as one `MontyNode.kind` oneof field (key + payload).
/// Mirrors [`encode_node`] arm for arm.
fn node_len(node: &MontyNode) -> usize {
    match node {
        MontyNode::Ellipsis => encoding::message::encoded_len(tag::ELLIPSIS, &pb::Unit {}),
        MontyNode::NotImplemented => encoding::message::encoded_len(tag::NOT_IMPLEMENTED, &pb::Unit {}),
        MontyNode::None => encoding::message::encoded_len(tag::NONE, &pb::Unit {}),
        MontyNode::Bool(b) => encoding::bool::encoded_len(tag::BOOLEAN, b),
        MontyNode::Int(i) => encoding::sint64::encoded_len(tag::INT, i),
        MontyNode::BigInt(bi) => encoding::message::encoded_len(tag::BIGINT, &bigint_to_proto(bi)),
        MontyNode::Float(f) => encoding::double::encoded_len(tag::FLOAT, f),
        MontyNode::Complex(c) => encoding::message::encoded_len(tag::COMPLEX, &complex_to_proto(c)),
        MontyNode::String(s) => encoding::string::encoded_len(tag::STR, s),
        MontyNode::Bytes(b) => encoding::bytes::encoded_len(tag::BYTES, b),
        MontyNode::List(ids) => submessage_len(tag::LIST, packed_ids_len(1, ids)),
        MontyNode::Tuple(ids) => submessage_len(tag::TUPLE, packed_ids_len(1, ids)),
        MontyNode::NamedTuple {
            type_name,
            field_names,
            values,
        } => submessage_len(tag::NAMED_TUPLE, named_tuple_len(type_name, field_names, values)),
        MontyNode::Dict(pairs) => submessage_len(tag::DICT, node_pairs_len(1, pairs)),
        MontyNode::Set(ids) => submessage_len(tag::SET, packed_ids_len(1, ids)),
        MontyNode::FrozenSet(ids) => submessage_len(tag::FROZEN_SET, packed_ids_len(1, ids)),
        MontyNode::Date(d) => encoding::message::encoded_len(tag::DATE, &date_to_proto(d)),
        MontyNode::DateTime(dt) => submessage_len(tag::DATETIME, datetime_len(dt)),
        MontyNode::Time(t) => submessage_len(tag::TIME, time_len(t)),
        MontyNode::TimeDelta(td) => encoding::message::encoded_len(tag::TIMEDELTA, &timedelta_to_proto(td)),
        MontyNode::TimeZone(tz) => submessage_len(tag::TIMEZONE, timezone_len(tz)),
        MontyNode::Exception { exc_type, arg } => {
            let name = exc_type.to_string();
            submessage_len(tag::EXCEPTION, str_len(1, &name) + opt_str_len(2, arg.as_deref()))
        }
        MontyNode::Type(t) => encoding::message::encoded_len(tag::TYPE, &builtin_type_to_pb(*t)),
        MontyNode::ClassType(class) => submessage_len(tag::TYPE, class_type_len(class)),
        MontyNode::ClassInstance {
            class_type,
            instance_id,
            attrs,
        } => submessage_len(
            tag::CLASS_INSTANCE,
            class_instance_len(*class_type, &uuid_to_pb(instance_id), attrs),
        ),
        MontyNode::Module { name, id, attrs } => submessage_len(tag::MODULE, module_len(name, &uuid_to_pb(id), attrs)),
        MontyNode::BuiltinFunction(bf) => encoding::string::encoded_len(tag::BUILTIN_FUNCTION, &bf.to_string()),
        MontyNode::Path(p) => encoding::string::encoded_len(tag::PATH, p),
        MontyNode::Decimal(d) => encoding::string::encoded_len(tag::DECIMAL, d),
        MontyNode::FileHandle(fh) => submessage_len(tag::FILE_HANDLE, file_handle_len(fh)),
        MontyNode::Function {
            name,
            docstring,
            is_async,
        } => submessage_len(tag::FUNCTION, function_len(name, docstring.as_deref(), *is_async)),
        MontyNode::Repr(r) => encoding::string::encoded_len(tag::REPR, r),
        MontyNode::Cycle(placeholder) => encoding::string::encoded_len(tag::CYCLE, placeholder),
    }
}

/// A `SourceRange` message encoded from the borrowed domain value, so the
/// filename is written in place rather than cloned into a `pb::SourceRange`.
fn encode_source_range(tag: u32, range: &SourceRange, buf: &mut impl BufMut) {
    encode_message_key(tag, source_range_len(range), buf);
    encode_str(1, &range.filename, buf);
    encode_uint32(2, range.start, buf);
    encode_uint32(3, range.end, buf);
}

/// Body length of [`encode_source_range`]'s message.
fn source_range_len(range: &SourceRange) -> usize {
    str_len(1, &range.filename) + uint32_len(2, range.start) + uint32_len(3, range.end)
}

/// Writes the key and length prefix of a length-delimited field.
fn encode_message_key(tag: u32, body_len: usize, buf: &mut impl BufMut) {
    encode_key(tag, WireType::LengthDelimited, buf);
    encode_varint(body_len as u64, buf);
}

/// Length of a length-delimited field: key + length varint + body.
fn submessage_len(tag: u32, body_len: usize) -> usize {
    key_len(tag) + encoded_len_varint(body_len as u64) + body_len
}

/// An `Indexes` message (`repeated uint32 items = 1`) as one oneof arm.
fn encode_indexes(tag: u32, ids: &[NodeId], buf: &mut impl BufMut) {
    encode_message_key(tag, packed_ids_len(1, ids), buf);
    encode_packed_ids(1, ids, buf);
}

/// Packed `repeated uint32` field of node ids, as prost encodes it: one
/// length-delimited entry holding every varint, skipped entirely when empty.
fn encode_packed_ids(tag: u32, ids: &[NodeId], buf: &mut impl BufMut) {
    if !ids.is_empty() {
        encode_message_key(tag, packed_body_len(ids), buf);
        for id in ids {
            encode_varint(u64::from(id.0), buf);
        }
    }
}

fn packed_ids_len(tag: u32, ids: &[NodeId]) -> usize {
    if ids.is_empty() {
        0
    } else {
        submessage_len(tag, packed_body_len(ids))
    }
}

/// Bytes of the varints inside a packed id field.
fn packed_body_len(ids: &[NodeId]) -> usize {
    ids.iter().map(|id| encoded_len_varint(u64::from(id.0))).sum()
}

/// `repeated NodePair` field: each entry is a length-delimited
/// `uint32 key = 1; uint32 value = 2` message with implicit presence.
fn encode_node_pairs(tag: u32, pairs: &[(NodeId, NodeId)], buf: &mut impl BufMut) {
    for (key, value) in pairs {
        encode_message_key(tag, node_pair_len(*key, *value), buf);
        encode_uint32(1, key.0, buf);
        encode_uint32(2, value.0, buf);
    }
}

fn node_pairs_len(tag: u32, pairs: &[(NodeId, NodeId)]) -> usize {
    pairs
        .iter()
        .map(|(key, value)| submessage_len(tag, node_pair_len(*key, *value)))
        .sum()
}

fn node_pair_len(key: NodeId, value: NodeId) -> usize {
    uint32_len(1, key.0) + uint32_len(2, value.0)
}

/// `NamedTupleNode` body: `string type_name = 1; repeated string
/// field_names = 2; repeated uint32 values = 3`.
fn named_tuple_len(type_name: &str, field_names: &[String], values: &[NodeId]) -> usize {
    str_len(1, type_name) + repeated_str_len(2, field_names) + packed_ids_len(3, values)
}

/// `Type` body for a class node: `string name = 1; Uuid id = 2; TypeOrigin
/// origin = 3; bool is_dataclass = 4; NodePairs attrs = 5`, attrs only when
/// non-empty (matching the generated encoder's absent field), then the
/// equality and hash rules in fields 6–9.
fn class_type_len(class: &ClassTypeNode) -> usize {
    str_len(1, &class.name)
        + encoding::message::encoded_len(2, &uuid_to_pb(&class.id))
        + int32_len(3, class_origin(class) as i32)
        + if class.is_dataclass {
            encoding::bool::encoded_len(4, &true)
        } else {
            0
        }
        + if class.attrs.is_empty() {
            0
        } else {
            submessage_len(5, node_pairs_len(1, &class.attrs))
        }
        + int32_len(6, class_eq_to_pb(&class.eq) as i32)
        + repeated_str_len(7, class.eq.field_names())
        + int32_len(8, class_hash_to_pb(&class.hash) as i32)
        + repeated_str_len(9, class.hash.field_names())
}

fn encode_class_type(class: &ClassTypeNode, buf: &mut impl BufMut) {
    encode_str(1, &class.name, buf);
    encoding::message::encode(2, &uuid_to_pb(&class.id), buf);
    encode_int32(3, class_origin(class) as i32, buf);
    if class.is_dataclass {
        encoding::bool::encode(4, &true, buf);
    }
    if !class.attrs.is_empty() {
        encode_message_key(5, node_pairs_len(1, &class.attrs), buf);
        encode_node_pairs(1, &class.attrs, buf);
    }
    encode_int32(6, class_eq_to_pb(&class.eq) as i32, buf);
    encode_repeated_str(7, class.eq.field_names(), buf);
    encode_int32(8, class_hash_to_pb(&class.hash) as i32, buf);
    encode_repeated_str(9, class.hash.field_names(), buf);
}

fn class_origin(class: &ClassTypeNode) -> pb::TypeOrigin {
    if class.host_defined {
        pb::TypeOrigin::Host
    } else {
        pb::TypeOrigin::Sandbox
    }
}

fn class_eq_to_pb(eq: &ClassEq) -> pb::ClassEq {
    match eq {
        ClassEq::Identity => pb::ClassEq::Identity,
        ClassEq::Fields(_) => pb::ClassEq::Fields,
        ClassEq::Custom => pb::ClassEq::Custom,
    }
}

fn class_hash_to_pb(hash: &ClassHash) -> pb::ClassHash {
    match hash {
        ClassHash::Identity => pb::ClassHash::Identity,
        ClassHash::Fields(_) => pb::ClassHash::Fields,
        ClassHash::Unhashable => pb::ClassHash::Unhashable,
        ClassHash::Custom => pb::ClassHash::Custom,
    }
}

/// `ClassInstanceNode` body: `uint32 class_type = 1; Uuid instance_id = 2;
/// NodePairs attrs = 3`.
fn class_instance_len(class_type: NodeId, id: &pb::Uuid, attrs: &[(NodeId, NodeId)]) -> usize {
    uint32_len(1, class_type.0) + encoding::message::encoded_len(2, id) + submessage_len(3, node_pairs_len(1, attrs))
}

/// `ModuleNode` body: `name = 1`, `id = 2`, `attrs = 3`.
fn module_len(name: &str, id: &pb::Uuid, attrs: &[(NodeId, NodeId)]) -> usize {
    str_len(1, name) + encoding::message::encoded_len(2, id) + submessage_len(3, node_pairs_len(1, attrs))
}

/// `DateTime` body: scalar fields 1–7 (implicit presence, skipped at
/// zero) plus explicit-presence `offset_seconds = 8` / `timezone_name = 9`.
fn datetime_len(dt: &MontyDateTime) -> usize {
    int32_len(1, dt.year)
        + uint32_len(2, u32::from(dt.month))
        + uint32_len(3, u32::from(dt.day))
        + uint32_len(4, u32::from(dt.hour))
        + uint32_len(5, u32::from(dt.minute))
        + uint32_len(6, u32::from(dt.second))
        + uint32_len(7, dt.microsecond)
        + dt.offset_seconds.map_or(0, |off| encoding::int32::encoded_len(8, &off))
        + opt_str_len(9, dt.timezone_name.as_deref())
}

fn encode_datetime(dt: &MontyDateTime, buf: &mut impl BufMut) {
    encode_int32(1, dt.year, buf);
    encode_uint32(2, u32::from(dt.month), buf);
    encode_uint32(3, u32::from(dt.day), buf);
    encode_uint32(4, u32::from(dt.hour), buf);
    encode_uint32(5, u32::from(dt.minute), buf);
    encode_uint32(6, u32::from(dt.second), buf);
    encode_uint32(7, dt.microsecond, buf);
    if let Some(off) = dt.offset_seconds {
        encoding::int32::encode(8, &off, buf);
    }
    encode_opt_str(9, dt.timezone_name.as_deref(), buf);
}

/// `Time` body: scalar fields 1–4 and `fold = 7` (implicit presence, skipped
/// at zero) plus explicit-presence `offset_seconds = 5` / `timezone_name = 6`.
fn time_len(t: &MontyTime) -> usize {
    uint32_len(1, u32::from(t.hour))
        + uint32_len(2, u32::from(t.minute))
        + uint32_len(3, u32::from(t.second))
        + uint32_len(4, t.microsecond)
        + t.offset_seconds.map_or(0, |off| encoding::int32::encoded_len(5, &off))
        + opt_str_len(6, t.timezone_name.as_deref())
        + uint32_len(7, u32::from(t.fold))
}

fn encode_time(t: &MontyTime, buf: &mut impl BufMut) {
    encode_uint32(1, u32::from(t.hour), buf);
    encode_uint32(2, u32::from(t.minute), buf);
    encode_uint32(3, u32::from(t.second), buf);
    encode_uint32(4, t.microsecond, buf);
    if let Some(off) = t.offset_seconds {
        encoding::int32::encode(5, &off, buf);
    }
    encode_opt_str(6, t.timezone_name.as_deref(), buf);
    encode_uint32(7, u32::from(t.fold), buf);
}

/// `TimeZone` body: `int32 offset_seconds = 1; optional string name = 2`.
fn timezone_len(tz: &MontyTimeZone) -> usize {
    int32_len(1, tz.offset_seconds) + opt_str_len(2, tz.name.as_deref())
}

/// `FileHandle` body: `string path = 1; string mode = 2;
/// uint64 position = 3`.
fn file_handle_len(fh: &MontyFileHandle) -> usize {
    str_len(1, &fh.path) + str_len(2, fh.mode.as_str()) + uint64_len(3, fh.position)
}

/// Body length of a `Function` message; `is_async` is skipped when false.
fn function_len(name: &str, docstring: Option<&str>, is_async: bool) -> usize {
    str_len(1, name)
        + opt_str_len(2, docstring)
        + if is_async {
            encoding::bool::encoded_len(3, &true)
        } else {
            0
        }
}

// --- proto3 field helpers, mirroring prost's generated default-skipping ---

/// Implicit-presence string field: skipped when empty.
fn encode_str(tag: u32, s: &str, buf: &mut impl BufMut) {
    if !s.is_empty() {
        encode_message_key(tag, s.len(), buf);
        buf.put_slice(s.as_bytes());
    }
}

fn str_len(tag: u32, s: &str) -> usize {
    if s.is_empty() { 0 } else { submessage_len(tag, s.len()) }
}

/// Explicit-presence (`optional`) string field: encoded whenever `Some`,
/// including `Some("")`.
fn encode_opt_str(tag: u32, s: Option<&str>, buf: &mut impl BufMut) {
    if let Some(s) = s {
        encode_message_key(tag, s.len(), buf);
        buf.put_slice(s.as_bytes());
    }
}

fn opt_str_len(tag: u32, s: Option<&str>) -> usize {
    s.map_or(0, |s| submessage_len(tag, s.len()))
}

/// Repeated string field: every element is encoded, including empty strings.
fn encode_repeated_str(tag: u32, items: &[String], buf: &mut impl BufMut) {
    for s in items {
        encode_message_key(tag, s.len(), buf);
        buf.put_slice(s.as_bytes());
    }
}

fn repeated_str_len(tag: u32, items: &[String]) -> usize {
    items.iter().map(|s| submessage_len(tag, s.len())).sum()
}

/// Implicit-presence `int32` field: skipped at zero.
fn encode_int32(tag: u32, value: i32, buf: &mut impl BufMut) {
    if value != 0 {
        encoding::int32::encode(tag, &value, buf);
    }
}

fn int32_len(tag: u32, value: i32) -> usize {
    if value == 0 {
        0
    } else {
        encoding::int32::encoded_len(tag, &value)
    }
}

/// Implicit-presence `uint32` field: skipped at zero.
fn encode_uint32(tag: u32, value: u32, buf: &mut impl BufMut) {
    if value != 0 {
        encoding::uint32::encode(tag, &value, buf);
    }
}

fn uint32_len(tag: u32, value: u32) -> usize {
    if value == 0 {
        0
    } else {
        encoding::uint32::encoded_len(tag, &value)
    }
}

/// Implicit-presence `uint64` field: skipped at zero.
fn encode_uint64(tag: u32, value: u64, buf: &mut impl BufMut) {
    if value != 0 {
        encoding::uint64::encode(tag, &value, buf);
    }
}

fn uint64_len(tag: u32, value: u64) -> usize {
    if value == 0 {
        0
    } else {
        encoding::uint64::encoded_len(tag, &value)
    }
}

// ============================================================================
// Decoding
// ============================================================================

/// Validates one generated node before retaining it in the domain arena.
/// Owned buffers transfer without copying; BigInt limbs and class boxes are
/// allocated under the same frame budget as the generated payload.
#[expect(clippy::inline_always, reason = "measured improvement in frame decode benchmarks")]
#[inline(always)]
fn node_from_proto(node: pb::MontyNode) -> Result<MontyNode, DecodeError> {
    let kind = node
        .kind
        .ok_or_else(|| to_decode_err(ProtoConvertError::MissingField("MontyNode.kind")))?;
    Ok(match kind {
        Kind::Ellipsis(_) => MontyNode::Ellipsis,
        Kind::NotImplemented(_) => MontyNode::NotImplemented,
        Kind::None(_) => MontyNode::None,
        Kind::Boolean(value) => MontyNode::Bool(value),
        Kind::Int(value) => MontyNode::Int(value),
        Kind::Float(value) => MontyNode::Float(value),
        Kind::Complex(value) => MontyNode::Complex(complex_from_proto(&value).map_err(to_decode_err)?),
        Kind::Str(value) => MontyNode::String(value),
        Kind::Bytes(value) => MontyNode::Bytes(value.into_inner()),
        Kind::List(value) => MontyNode::List(value.0.into_inner()),
        Kind::Tuple(value) => MontyNode::Tuple(value.0.into_inner()),
        Kind::Set(value) => MontyNode::Set(value.0.into_inner()),
        Kind::FrozenSet(value) => MontyNode::FrozenSet(value.0.into_inner()),
        Kind::NamedTuple(value) => MontyNode::NamedTuple {
            type_name: value.type_name,
            field_names: value.field_names.into_inner(),
            values: value.values.into_inner(),
        },
        Kind::Dict(value) => MontyNode::Dict(value.0.into_inner()),
        Kind::Path(value) => MontyNode::Path(value),
        // Validated by whoever turns the text into a `Decimal`: the sandbox parses
        // it, the bindings call their own `Decimal` constructor.
        Kind::Decimal(value) => MontyNode::Decimal(value),
        Kind::Function(value) => MontyNode::Function {
            name: value.name,
            docstring: value.docstring,
            is_async: value.is_async,
        },
        Kind::Repr(value) => MontyNode::Repr(value),
        Kind::Cycle(value) => MontyNode::Cycle(value),
        Kind::Bigint(value) => MontyNode::BigInt(bigint_from_proto(value)?),
        Kind::Type(value) => type_to_node(value)?,
        Kind::ClassInstance(value) => {
            let instance_id = value
                .instance_id
                .ok_or_else(|| to_decode_err(ProtoConvertError::MissingField("ClassInstanceNode.instance_id")))?;
            let attrs = value
                .attrs
                .ok_or_else(|| to_decode_err(ProtoConvertError::MissingField("ClassInstanceNode.attrs")))?;
            MontyNode::ClassInstance {
                class_type: NodeId(value.class_type),
                instance_id: pb_uuid_to_monty(&instance_id, "ClassInstanceNode.instance_id")?,
                attrs: attrs.0.into_inner(),
            }
        }
        Kind::Module(value) => {
            let id = value
                .id
                .ok_or_else(|| to_decode_err(ProtoConvertError::MissingField("ModuleNode.id")))?;
            let attrs = value
                .attrs
                .ok_or_else(|| to_decode_err(ProtoConvertError::MissingField("ModuleNode.attrs")))?;
            MontyNode::Module {
                name: value.name,
                id: pb_uuid_to_monty(&id, "ModuleNode.id")?,
                attrs: attrs.0.into_inner(),
            }
        }
        Kind::Date(value) => MontyNode::Date(date_from_proto(&value).map_err(to_decode_err)?),
        Kind::Datetime(value) => MontyNode::DateTime(datetime_from_proto(value).map_err(to_decode_err)?),
        Kind::Time(value) => MontyNode::Time(time_from_proto(value).map_err(to_decode_err)?),
        Kind::Timedelta(value) => MontyNode::TimeDelta(timedelta_from_proto(&value).map_err(to_decode_err)?),
        Kind::Timezone(value) => MontyNode::TimeZone(MontyTimeZone {
            offset_seconds: timezone_offset(value.offset_seconds, "TimeZone.offset_seconds").map_err(to_decode_err)?,
            name: value.name,
        }),
        Kind::Exception(value) => {
            let (exc_type, arg) = exc_type_from_wire(value.exc_type, value.arg, decode_budget::charge)?;
            MontyNode::Exception { exc_type, arg }
        }
        Kind::BuiltinFunction(name) => MontyNode::BuiltinFunction(
            name.parse::<BuiltinsFunctions>()
                .map_err(|_| to_decode_err(ProtoConvertError::UnknownBuiltinFunction(name)))?,
        ),
        Kind::FileHandle(value) => MontyNode::FileHandle(MontyFileHandle {
            mode: value
                .mode
                .parse()
                .map_err(|_| to_decode_err(ProtoConvertError::InvalidFileMode(value.mode)))?,
            path: value.path,
            position: value.position,
        }),
        // The schema reserves UUID values, but Monty does not support them yet.
        Kind::Uuid(_) => return Err(to_decode_err(ProtoConvertError::MissingField("MontyNode.kind"))),
    })
}

/// Decodes one length-delimited sub-message into a fresh `M` (the generated
/// leaf and container types). The arena is flat, so `message::merge`'s
/// recursion limit only ever sees a fixed two or three levels here.
fn merge_message<M: Message + Default>(
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
) -> Result<M, DecodeError> {
    let mut msg = M::default();
    encoding::message::merge(wire_type, &mut msg, buf, ctx)?;
    Ok(msg)
}

/// Decodes one `repeated uint32` field of node ids (packed or not) straight
/// into `ids`. A packed run of `n` bytes holds at most `n` ids, so that many
/// slots are charged and reserved before any is read; no temporary vector.
fn merge_ids(
    wire_type: WireType,
    buf: &mut impl Buf,
    ctx: DecodeContext,
    ids: &mut BudgetVec<NodeId>,
) -> Result<(), DecodeError> {
    let mut id = 0u32;
    if wire_type == WireType::LengthDelimited {
        // the same length checks as prost's packed `merge_loop`
        let len = decode_varint(buf)?;
        let len = usize::try_from(len)
            .ok()
            .filter(|len| *len <= buf.remaining())
            .ok_or_else(|| to_decode_err("buffer underflow"))?;
        reserve_charged(ids, len)?;
        let end = buf.remaining() - len;
        while buf.remaining() > end {
            encoding::uint32::merge(WireType::Varint, &mut id, buf, ctx.clone())?;
            ids.try_push_reserved(NodeId(id))?;
        }
        if buf.remaining() == end {
            Ok(())
        } else {
            Err(to_decode_err("delimited length exceeded"))
        }
    } else {
        encoding::uint32::merge(wire_type, &mut id, buf, ctx)?;
        push_charged(ids, NodeId(id))
    }
}

/// Bytes charged per reference to a node. A host binding turns each reference
/// into a pointer-sized container entry, often through a temporary vector, so
/// the 4-byte [`NodeId`] alone would let a list of repeated references
/// materialise at several times the budget.
const REFERENCE_COST: usize = 2 * size_of::<usize>();

/// Budget charge for a reference-buffer slot, including host-container headroom.
trait DecodeCost {
    const COST: usize;
}

impl DecodeCost for NodeId {
    const COST: usize = REFERENCE_COST;
}

impl DecodeCost for (NodeId, NodeId) {
    const COST: usize = 2 * REFERENCE_COST;
}

/// Appends references, including host-container headroom in any growth charge.
fn push_charged<T: DecodeCost>(vec: &mut BudgetVec<T>, item: T) -> Result<(), DecodeError> {
    if vec.len() == vec.capacity() {
        let new_capacity = vec
            .capacity()
            .checked_mul(2)
            .ok_or_else(decode_budget::exhausted)?
            .max(MIN_VEC_CAPACITY);
        reserve_charged(vec, new_capacity - vec.len())?;
    }
    vec.try_push_reserved(item)
}

/// Charges a full replacement buffer, including the host-reference allowance.
fn reserve_charged<T: DecodeCost>(vec: &mut BudgetVec<T>, additional: usize) -> Result<(), DecodeError> {
    let capacity = vec.len().checked_add(additional).ok_or_else(decode_budget::exhausted)?;
    vec.try_reserve_capacity_with_overhead(capacity, T::COST - size_of::<T>())
}

/// Maps a semantic validation failure onto prost's decode error so it
/// surfaces through the normal frame-decode path.
//
// `DecodeError::new` is deprecated but has no public replacement in prost
// 0.14 (`DecodeErrorKind` is crate-private); the deprecation note itself
// acknowledges external users. Revisit when prost ships a public constructor.
#[expect(deprecated)]
fn to_decode_err(err: impl Display) -> DecodeError {
    let mut buffer = [0; 512];
    let mut cursor = Cursor::new(buffer.as_mut_slice());
    if write!(cursor, "{err}").is_ok() {
        let len = usize::try_from(cursor.position()).expect("bounded error buffer");
        DecodeError::new(str::from_utf8(&buffer[..len]).expect("Display writes UTF-8").to_owned())
    } else {
        DecodeError::new("invalid wire value (error message exceeds 512 bytes)")
    }
}

// ============================================================================
// Direct contiguous-slice decoding for hot arena nodes
// ============================================================================

/// Maximum number of `NodePair` slots pre-reserved in one probe when growing
/// `Dict` pair buffers.
const MAX_PAIR_PROBE_RESERVE: usize = 256;

type KeyField<'a> = (u32, WireType, &'a [u8]);

/// Pushes a decoded node into `out`, reusing already-reserved capacity when present.
#[inline]
fn push_node(out: &mut BudgetVec<MontyNode>, node: MontyNode) -> Result<(), DecodeError> {
    if out.len() < out.capacity() {
        out.try_push_reserved(node)
    } else {
        out.try_push(node)
    }
}

/// Decodes one `MontyNode` message directly from a contiguous wire slice into `out`.
///
/// Single-field hot variants (`Int`, `String`, `List`, `Tuple`, `Set`, `FrozenSet`,
/// `Dict`, `Bytes`, `Bool`, `Float`, `None`, `Ellipsis`, `NotImplemented`) decode
/// and push directly into `out` without constructing a temporary `pb::MontyNode` or
/// returning `Result<MontyNode, DecodeError>` by value across call frames.
/// Rare variants and multi-field messages (duplicate fields or unknown fields)
/// fall through to `pb::MontyNode::merge_field` for identical merging semantics.
#[inline]
fn decode_node_into(bytes: &[u8], ctx: &DecodeContext, out: &mut BudgetVec<MontyNode>) -> Result<(), DecodeError> {
    let [first, tail @ ..] = bytes else {
        return Err(to_decode_err(ProtoConvertError::MissingField("MontyNode.kind")));
    };

    let key_byte = *first;
    let (tag, wire_type, rest) = if key_byte < 0x80 {
        let tag = u32::from(key_byte >> 3);
        if tag == 0 {
            return Err(error("invalid tag value: 0"));
        }
        let wire_type = match key_byte & 7 {
            0 => WireType::Varint,
            1 => WireType::SixtyFourBit,
            2 => WireType::LengthDelimited,
            3 => WireType::StartGroup,
            4 => WireType::EndGroup,
            5 => WireType::ThirtyTwoBit,
            _ => return Err(error("invalid wire type")),
        };
        (tag, wire_type, tail)
    } else if let [_, b1, tail2 @ ..] = bytes
        && *b1 < 0x80
    {
        // Field numbers 16..=27 (Dict, Set, FrozenSet, NamedTuple, etc.) encode as 2-byte varint keys.
        let key = u32::from(key_byte & 0x7f) | (u32::from(*b1) << 7);
        let tag = key >> 3;
        if tag == 0 {
            return Err(error("invalid tag value: 0"));
        }
        let wire_type = match key & 7 {
            0 => WireType::Varint,
            1 => WireType::SixtyFourBit,
            2 => WireType::LengthDelimited,
            3 => WireType::StartGroup,
            4 => WireType::EndGroup,
            5 => WireType::ThirtyTwoBit,
            _ => return Err(error("invalid wire type")),
        };
        (tag, wire_type, tail2)
    } else {
        return decode_node_multibyte_tag(bytes, ctx, out);
    };

    match try_decode_hot_node_into(tag, wire_type, rest, ctx, out) {
        Ok(true) => Ok(()),
        Ok(false) => merge_node_general_into(tag, wire_type, rest, ctx, out),
        Err(err) => Err(err),
    }
}

#[cold]
#[inline(never)]
fn decode_node_multibyte_tag(
    bytes: &[u8],
    ctx: &DecodeContext,
    out: &mut BudgetVec<MontyNode>,
) -> Result<(), DecodeError> {
    let (tag, wire_type, key_len) = read_key_slice(bytes)?;
    let Some((_, rest)) = bytes.split_at_checked(key_len) else {
        return Err(error("buffer underflow"));
    };
    merge_node_general_into(tag, wire_type, rest, ctx, out)
}

/// Fast path for single-field hot `MontyNode` variants, pushing directly into `out`.
///
/// Returns `Ok(true)` if the node was decoded and pushed, `Ok(false)` if the variant
/// or trailing fields require `pb::MontyNode` merging. Any decode error on a matched
/// variant carries the same `"MontyNode.kind"` stack frame as `pb::MontyNode::merge_field`.
#[inline]
fn try_decode_hot_node_into(
    tag: u32,
    wire_type: WireType,
    rest: &[u8],
    ctx: &DecodeContext,
    out: &mut BudgetVec<MontyNode>,
) -> Result<bool, DecodeError> {
    try_decode_hot_node_into_inner(tag, wire_type, rest, ctx, out).map_err(|mut err| {
        err.push("MontyNode", "kind");
        err
    })
}

#[inline]
fn try_decode_hot_node_into_inner(
    tag: u32,
    wire_type: WireType,
    rest: &[u8],
    ctx: &DecodeContext,
    out: &mut BudgetVec<MontyNode>,
) -> Result<bool, DecodeError> {
    if wire_type == WireType::LengthDelimited {
        match tag {
            tag::STR => {
                let (sub, after) = read_subslice_split(rest)?;
                let value = decode_str_slice(sub)?;
                if after.is_empty() {
                    push_node(out, MontyNode::String(value))?;
                    return Ok(true);
                }
                finish_trailing_node(
                    pb::MontyNode {
                        kind: Some(Kind::Str(value)),
                    },
                    after,
                    ctx,
                    out,
                )?;
                return Ok(true);
            }
            tag::BYTES => {
                let (sub, after) = read_subslice_split(rest)?;
                let value = decode_bytes_slice(sub)?;
                if after.is_empty() {
                    push_node(out, MontyNode::Bytes(value))?;
                    return Ok(true);
                }
                finish_trailing_node(
                    pb::MontyNode {
                        kind: Some(Kind::Bytes(value.into())),
                    },
                    after,
                    ctx,
                    out,
                )?;
                return Ok(true);
            }
            tag::LIST | tag::TUPLE | tag::SET | tag::FROZEN_SET => {
                let (sub, after) = read_subslice_split(rest)?;
                let ids = decode_indexes_slice(sub, ctx)?;
                if after.is_empty() {
                    let node = match tag {
                        tag::LIST => MontyNode::List(ids),
                        tag::TUPLE => MontyNode::Tuple(ids),
                        tag::SET => MontyNode::Set(ids),
                        _ => MontyNode::FrozenSet(ids),
                    };
                    push_node(out, node)?;
                    return Ok(true);
                }
                let kind = match tag {
                    tag::LIST => Kind::List(WireIndexes(ids.into())),
                    tag::TUPLE => Kind::Tuple(WireIndexes(ids.into())),
                    tag::SET => Kind::Set(WireIndexes(ids.into())),
                    _ => Kind::FrozenSet(WireIndexes(ids.into())),
                };
                finish_trailing_node(pb::MontyNode { kind: Some(kind) }, after, ctx, out)?;
                return Ok(true);
            }
            tag::DICT => {
                let (sub, after) = read_subslice_split(rest)?;
                let pairs = decode_node_pairs_slice(sub, ctx)?;
                if after.is_empty() {
                    push_node(out, MontyNode::Dict(pairs))?;
                    return Ok(true);
                }
                finish_trailing_node(
                    pb::MontyNode {
                        kind: Some(Kind::Dict(WireNodePairs(pairs.into()))),
                    },
                    after,
                    ctx,
                    out,
                )?;
                return Ok(true);
            }
            tag::NONE | tag::ELLIPSIS | tag::NOT_IMPLEMENTED => {
                let (sub, after) = read_subslice_split(rest)?;
                if after.is_empty() && sub.is_empty() {
                    let node = match tag {
                        tag::NONE => MontyNode::None,
                        tag::ELLIPSIS => MontyNode::Ellipsis,
                        _ => MontyNode::NotImplemented,
                    };
                    push_node(out, node)?;
                    return Ok(true);
                }
                return Ok(false);
            }
            _ => return Ok(false),
        }
    } else if wire_type == WireType::Varint {
        match tag {
            tag::INT => {
                let (raw, after) = read_varint_split(rest)?;
                let value = decode_zigzag_i64(raw);
                if after.is_empty() {
                    push_node(out, MontyNode::Int(value))?;
                    return Ok(true);
                }
                finish_trailing_node(
                    pb::MontyNode {
                        kind: Some(Kind::Int(value)),
                    },
                    after,
                    ctx,
                    out,
                )?;
                return Ok(true);
            }
            tag::BOOLEAN => {
                let (raw, after) = read_varint_split(rest)?;
                let value = raw != 0;
                if after.is_empty() {
                    push_node(out, MontyNode::Bool(value))?;
                    return Ok(true);
                }
                finish_trailing_node(
                    pb::MontyNode {
                        kind: Some(Kind::Boolean(value)),
                    },
                    after,
                    ctx,
                    out,
                )?;
                return Ok(true);
            }
            _ => return Ok(false),
        }
    } else if wire_type == WireType::SixtyFourBit && tag == tag::FLOAT {
        let Some((val_bytes, after)) = rest.split_at_checked(8) else {
            return Err(error("buffer underflow"));
        };
        let value = f64::from_le_bytes(val_bytes.try_into().expect("checked len == 8"));
        if after.is_empty() {
            push_node(out, MontyNode::Float(value))?;
            return Ok(true);
        }
        finish_trailing_node(
            pb::MontyNode {
                kind: Some(Kind::Float(value)),
            },
            after,
            ctx,
            out,
        )?;
        return Ok(true);
    }

    Ok(false)
}

#[cold]
#[inline(never)]
fn finish_trailing_node(
    msg: pb::MontyNode,
    slice: &[u8],
    ctx: &DecodeContext,
    out: &mut BudgetVec<MontyNode>,
) -> Result<(), DecodeError> {
    let node = finish_node_merge(msg, slice, ctx)?;
    push_node(out, node)
}

/// Completes decoding a `MontyNode` that carried multiple fields or rare variants.
#[cold]
#[inline(never)]
fn merge_node_general_into(
    first_tag: u32,
    first_wire_type: WireType,
    rest: &[u8],
    ctx: &DecodeContext,
    out: &mut BudgetVec<MontyNode>,
) -> Result<(), DecodeError> {
    let mut msg = pb::MontyNode::default();
    let mut slice = rest;
    msg.merge_field(first_tag, first_wire_type, &mut slice, ctx.clone())?;
    finish_trailing_node(msg, slice, ctx, out)
}

/// Merges any trailing fields of a `MontyNode` and converts it to the domain node.
#[cold]
#[inline(never)]
fn finish_node_merge(mut msg: pb::MontyNode, mut slice: &[u8], ctx: &DecodeContext) -> Result<MontyNode, DecodeError> {
    while let Some((tag, wire_type, after_key)) = read_key_split(slice)? {
        slice = after_key;
        msg.merge_field(tag, wire_type, &mut slice, ctx.clone())?;
    }
    node_from_proto(msg)
}

/// Decodes a `WireIndexes` message directly from a contiguous slice.
///
/// Hoists the dominant single-packed-field layout (`0x0a <len> <u32 varints>`)
/// and uses a tight 32-bit varint loop with slice-pattern advancement.
fn decode_indexes_slice(bytes: &[u8], ctx: &DecodeContext) -> Result<Vec<NodeId>, DecodeError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }

    if let [0x0a, tail @ ..] = bytes {
        let (packed, after) = read_subslice_split(tail)?;
        if after.is_empty() {
            if packed.is_empty() {
                return Ok(Vec::new());
            }
            let mut ids = BudgetVec::new();
            reserve_charged(&mut ids, packed.len())?;
            decode_packed_u32_slice(packed, &mut ids)?;
            return Ok(ids.into_inner());
        }
    }

    decode_indexes_slice_general(bytes, ctx)
}

#[cold]
#[inline(never)]
fn decode_indexes_slice_general(bytes: &[u8], ctx: &DecodeContext) -> Result<Vec<NodeId>, DecodeError> {
    let mut ids = BudgetVec::new();
    let mut slice = bytes;
    while let Some((tag, wire_type, after_key)) = read_key_split(slice)? {
        slice = after_key;
        if tag == 1 {
            if wire_type == WireType::LengthDelimited {
                let (packed, after) = read_subslice_split(slice)?;
                slice = after;
                if !packed.is_empty() {
                    reserve_charged(&mut ids, packed.len())?;
                    decode_packed_u32_slice(packed, &mut ids)?;
                }
            } else {
                merge_ids(wire_type, &mut slice, ctx.clone(), &mut ids)?;
            }
        } else {
            skip_field(wire_type, tag, &mut slice, ctx.clone())?;
        }
    }
    Ok(ids.into_inner())
}

/// Decodes a packed run of `uint32` varints into pre-reserved `ids`.
#[inline]
fn decode_packed_u32_slice(mut rem: &[u8], ids: &mut BudgetVec<NodeId>) -> Result<(), DecodeError> {
    while let [b0, tail @ ..] = rem {
        let b0 = *b0;
        if b0 < 0x80 {
            ids.try_push_reserved(NodeId(u32::from(b0)))?;
            rem = tail;
        } else if let [_, b1, tail2 @ ..] = rem
            && *b1 < 0x80
        {
            ids.try_push_reserved(NodeId(u32::from(b0 & 0x7f) | (u32::from(*b1) << 7)))?;
            rem = tail2;
        } else if let [_, b1, b2, tail3 @ ..] = rem
            && *b2 < 0x80
        {
            ids.try_push_reserved(NodeId(
                u32::from(b0 & 0x7f) | (u32::from(*b1 & 0x7f) << 7) | (u32::from(*b2) << 14),
            ))?;
            rem = tail3;
        } else {
            let (val, after) = read_u32_varint_slow(rem)?;
            ids.try_push_reserved(NodeId(val))?;
            rem = after;
        }
    }
    Ok(())
}

/// Decodes a `WireNodePairs` message directly from a contiguous slice.
///
/// Pre-sizes the pair buffer from the message's wire byte length when it begins
/// with a pair entry so typical small dicts (e.g. 5–16 entries) allocate once
/// without geometric reallocation.
fn decode_node_pairs_slice(bytes: &[u8], ctx: &DecodeContext) -> Result<Vec<(NodeId, NodeId)>, DecodeError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut pairs = BudgetVec::new();
    let mut slice = bytes;
    while let Some((tag, wire_type, after_key)) = read_key_split(slice)? {
        slice = after_key;
        if tag == 1 {
            check_wire_type(WireType::LengthDelimited, wire_type)?;
            let (pair_bytes, after) = read_subslice_split(slice)?;
            slice = after;
            let pair = decode_node_pair_slice(pair_bytes, ctx)?;
            if pairs.len() == pairs.capacity() {
                let base_grow = pairs.capacity().saturating_mul(2).max(MIN_VEC_CAPACITY);
                let max_probe = base_grow
                    .saturating_mul(4)
                    .saturating_sub(pairs.len().saturating_add(1))
                    .min(MAX_PAIR_PROBE_RESERVE);
                let lookahead = count_leading_node_pairs(slice, max_probe)?;
                let additional = base_grow.saturating_sub(pairs.len()).max(lookahead.saturating_add(1));
                reserve_charged(&mut pairs, additional)?;
            }
            pairs.try_push_reserved(pair)?;
        } else {
            skip_field(wire_type, tag, &mut slice, ctx.clone())?;
        }
    }
    Ok(pairs.into_inner())
}

/// Counts up to `limit` contiguous canonical tag-1 (`0x0a`) `NodePair` entries at the
/// start of `rem` without charging or decoding payloads, so unknown fields never inflate
/// the `Dict` pair reservation.
#[inline]
fn count_leading_node_pairs(mut rem: &[u8], limit: usize) -> Result<usize, DecodeError> {
    let mut count = 0usize;
    while count < limit {
        let Some((tag, wire_type, after_key)) = read_key_split(rem)? else {
            break;
        };
        if tag != 1 || wire_type != WireType::LengthDelimited {
            break;
        }
        let Ok((_, after)) = read_subslice_split(after_key) else {
            break;
        };
        count += 1;
        rem = after;
    }
    Ok(count)
}

/// Decodes one `NodePair` (`uint32 key = 1; uint32 value = 2`) directly from a slice.
///
/// Handles 1-, 2-, and 3-byte varint keys and values directly in 32-bit registers
/// without constructing `pb::NodePair`.
#[inline]
fn decode_node_pair_slice(bytes: &[u8], ctx: &DecodeContext) -> Result<(NodeId, NodeId), DecodeError> {
    if let [0x08, tail @ ..] = bytes {
        let (key, after_key) = read_u32_varint_split(tail)?;
        if let [0x10, val_tail @ ..] = after_key {
            let (val, rest) = read_u32_varint_split(val_tail)?;
            if rest.is_empty() {
                return Ok((NodeId(key), NodeId(val)));
            }
        }
    }
    decode_node_pair_general(bytes, ctx)
}

/// Fallback `NodePair` merger for omitted defaults, reversed fields, duplicates or unknown fields.
#[cold]
#[inline(never)]
fn decode_node_pair_general(bytes: &[u8], ctx: &DecodeContext) -> Result<(NodeId, NodeId), DecodeError> {
    let mut pair = pb::NodePair::default();
    let mut slice = bytes;
    while let Some((tag, wire_type, after_key)) = read_key_split(slice)? {
        slice = after_key;
        pair.merge_field(tag, wire_type, &mut slice, ctx.clone())?;
    }
    Ok((NodeId(pair.key), NodeId(pair.value)))
}

/// Decodes a fresh UTF-8 `String` directly from a validated wire slice.
///
/// Charges the exact byte count before validating UTF-8 or allocating, matching
/// `budgeted_prost::encoding::string::merge` without temporary wrapper moves.
#[inline]
fn decode_str_slice(src: &[u8]) -> Result<String, DecodeError> {
    if src.is_empty() {
        return Ok(String::new());
    }
    decode_budget::charge(src.len())?;
    let text = str::from_utf8(src).map_err(|_| error("invalid string value: data is not UTF-8 encoded"))?;
    let mut out = String::new();
    out.try_reserve_exact(src.len())
        .map_err(|_| decode_budget::exhausted())?;
    out.push_str(text);
    Ok(out)
}

/// Decodes a fresh byte buffer directly from a wire slice.
#[inline]
fn decode_bytes_slice(src: &[u8]) -> Result<Vec<u8>, DecodeError> {
    if src.is_empty() {
        return Ok(Vec::new());
    }
    decode_budget::charge(src.len())?;
    let mut out = Vec::new();
    out.try_reserve_exact(src.len())
        .map_err(|_| decode_budget::exhausted())?;
    out.extend_from_slice(src);
    Ok(out)
}

/// Reads a length-delimited wire subslice, returning `(payload, remaining_slice)`.
#[inline]
fn read_subslice_split(bytes: &[u8]) -> Result<(&[u8], &[u8]), DecodeError> {
    let (len, after_len) = read_u32_varint_split(bytes)?;
    let len = len as usize;
    let Some((payload, after)) = after_len.split_at_checked(len) else {
        return Err(error("buffer underflow"));
    };
    Ok((payload, after))
}

/// Decodes a protobuf field key from a slice, returning `(tag, wire_type, remaining_slice)`.
#[inline]
fn read_key_split(bytes: &[u8]) -> Result<Option<KeyField<'_>>, DecodeError> {
    let [first, tail @ ..] = bytes else {
        return Ok(None);
    };
    if *first < 0x80 {
        let tag = u32::from(first >> 3);
        if tag == 0 {
            return Err(error("invalid tag value: 0"));
        }
        let wire_type = match first & 7 {
            0 => WireType::Varint,
            1 => WireType::SixtyFourBit,
            2 => WireType::LengthDelimited,
            3 => WireType::StartGroup,
            4 => WireType::EndGroup,
            5 => WireType::ThirtyTwoBit,
            _ => return Err(error("invalid wire type")),
        };
        Ok(Some((tag, wire_type, tail)))
    } else {
        let mut slice = bytes;
        let (tag, wire_type) = decode_key(&mut slice)?;
        Ok(Some((tag, wire_type, slice)))
    }
}

/// Decodes a protobuf field key from a slice, returning `(tag, wire_type, bytes_consumed)`.
#[inline]
fn read_key_slice(bytes: &[u8]) -> Result<(u32, WireType, usize), DecodeError> {
    let Some((tag, wire_type, rest)) = read_key_split(bytes)? else {
        return Err(error("invalid varint"));
    };
    Ok((tag, wire_type, bytes.len() - rest.len()))
}

/// Decodes a `u32` LEB128 varint from a slice, returning `(value, remaining_slice)`.
///
/// Keeps 1-, 2-, and 3-byte varints (covering IDs up to 2,097,151 and lengths
/// up to 2 MiB) in 32-bit registers with zero bounds-check duplication.
#[inline]
fn read_u32_varint_split(bytes: &[u8]) -> Result<(u32, &[u8]), DecodeError> {
    let [b0, tail @ ..] = bytes else {
        return Err(error("invalid varint"));
    };
    let b0 = *b0;
    if b0 < 0x80 {
        return Ok((u32::from(b0), tail));
    }
    if let [_, b1, tail2 @ ..] = bytes
        && *b1 < 0x80
    {
        return Ok((u32::from(b0 & 0x7f) | (u32::from(*b1) << 7), tail2));
    }
    if let [_, b1, b2, tail3 @ ..] = bytes
        && *b2 < 0x80
    {
        return Ok((
            u32::from(b0 & 0x7f) | (u32::from(*b1 & 0x7f) << 7) | (u32::from(*b2) << 14),
            tail3,
        ));
    }
    read_u32_varint_slow(bytes)
}

#[cold]
#[inline(never)]
fn read_u32_varint_slow(bytes: &[u8]) -> Result<(u32, &[u8]), DecodeError> {
    let mut slice = bytes;
    let value = decode_varint(&mut slice)?;
    let value = u32::try_from(value).map_err(|_| error("invalid varint"))?;
    Ok((value, slice))
}

/// Decodes a `u64` LEB128 varint from a slice, returning `(value, remaining_slice)`.
#[inline]
fn read_varint_split(bytes: &[u8]) -> Result<(u64, &[u8]), DecodeError> {
    let [b0, tail @ ..] = bytes else {
        return Err(error("invalid varint"));
    };
    let b0 = *b0;
    if b0 < 0x80 {
        return Ok((u64::from(b0), tail));
    }
    if let [_, b1, tail2 @ ..] = bytes
        && *b1 < 0x80
    {
        return Ok((u64::from(b0 & 0x7f) | (u64::from(*b1) << 7), tail2));
    }
    if let [_, b1, b2, tail3 @ ..] = bytes
        && *b2 < 0x80
    {
        return Ok((
            u64::from(b0 & 0x7f) | (u64::from(*b1 & 0x7f) << 7) | (u64::from(*b2) << 14),
            tail3,
        ));
    }
    decode_varint_slice_slow(bytes)
}

/// Attempts to decode a `u64` varint wholly contained in `chunk`, returning its
/// byte length and value, or `Ok(None)` when a multi-byte varint may span into
/// the next `Buf` chunk.
#[inline]
fn try_decode_varint_prefix(chunk: &[u8]) -> Result<Option<(usize, u64)>, DecodeError> {
    let mut slice = chunk;
    let limit = chunk.len().min(10);
    for (i, &b) in chunk[..limit].iter().enumerate() {
        if b < 0x80 {
            return Ok(Some((i + 1, decode_varint(&mut slice)?)));
        }
    }
    if chunk.len() >= 10 {
        return Ok(Some((10, decode_varint(&mut slice)?)));
    }
    Ok(None)
}

/// Slow path for 3–10 byte varints and malformed varints on contiguous slices.
#[cold]
#[inline(never)]
fn decode_varint_slice_slow(bytes: &[u8]) -> Result<(u64, &[u8]), DecodeError> {
    let mut slice = bytes;
    let val = decode_varint(&mut slice)?;
    Ok((val, slice))
}

/// Decodes protobuf zigzag-encoded `sint64`.
#[inline]
const fn decode_zigzag_i64(raw: u64) -> i64 {
    (raw >> 1).cast_signed() ^ -(raw & 1).cast_signed()
}

// ============================================================================
// Leaf conversions and validation (the wire is untrusted)
// ============================================================================

/// Encodes a [`MontyUuid`] as the wire `Uuid` message (16 raw bytes).
pub(crate) fn uuid_to_pb(uuid: &MontyUuid) -> pb::Uuid {
    pb::Uuid {
        data: uuid.as_bytes().to_vec().into(),
    }
}

/// Validates a wire `Uuid`: exactly 16 bytes, anything else is rejected.
fn pb_uuid_to_monty(uuid: &pb::Uuid, field: &'static str) -> Result<MontyUuid, DecodeError> {
    MontyUuid::try_from_slice(&uuid.data).ok_or_else(|| {
        to_decode_err(ProtoConvertError::InvalidValue {
            field,
            reason: format!("uuid must be 16 bytes, got {}", uuid.data.len()),
        })
    })
}

/// Encodes a builtin [`MontyType`] as the wire `Type` message: only its
/// Display name (origin BUILTIN, no id). Class types are [`ClassTypeNode`]s
/// and encode via [`encode_class_type`].
fn builtin_type_to_pb(t: MontyType) -> pb::Type {
    pb::Type {
        name: t.to_string(),
        origin: pb::TypeOrigin::Builtin as i32,
        ..pb::Type::default()
    }
}

/// Validates a wire `Type`, budgeting the class box. Its strings and attribute
/// buffers have already been charged during decoding.
/// BUILTIN must not carry an id or attrs; SANDBOX/HOST must carry an id.
fn type_to_node(ty: pb::Type) -> Result<MontyNode, DecodeError> {
    let origin = pb::TypeOrigin::try_from(ty.origin).map_err(|_| {
        to_decode_err(ProtoConvertError::InvalidValue {
            field: "Type.origin",
            reason: format!("unknown origin {}", ty.origin),
        })
    })?;
    let invalid = |reason: &str| {
        to_decode_err(ProtoConvertError::InvalidValue {
            field: "Type",
            reason: reason.to_owned(),
        })
    };
    match origin {
        pb::TypeOrigin::Unspecified => Err(invalid("origin must be specified")),
        pb::TypeOrigin::Builtin => {
            if ty.id.is_some() {
                Err(invalid("a builtin type must not carry an id"))
            } else if ty.attrs.is_some() {
                Err(invalid("a builtin type must not carry attrs"))
            } else {
                MontyType::from_type_name(&ty.name)
                    .map(MontyNode::Type)
                    .ok_or_else(|| to_decode_err(ProtoConvertError::UnknownType(ty.name)))
            }
        }
        pb::TypeOrigin::Sandbox | pb::TypeOrigin::Host => {
            let id = ty.id.ok_or_else(|| invalid("a class type must carry an id"))?;
            Ok(MontyNode::ClassType(decode_budget::boxed(ClassTypeNode {
                name: ty.name,
                id: pb_uuid_to_monty(&id, "Type.id")?,
                host_defined: origin == pb::TypeOrigin::Host,
                is_dataclass: ty.is_dataclass,
                attrs: ty.attrs.map_or_default(|attrs| attrs.0.into_inner()),
                eq: class_eq_from_pb(ty.eq, ty.eq_fields.into_inner()),
                hash: class_hash_from_pb(ty.hash, ty.hash_fields.into_inner()),
            })?))
        }
    }
}

/// Reads a `Type`'s `eq` rule. An unknown value is a rule this build cannot
/// replay, so it reads as [`ClassEq::Custom`]; field names only count for
/// `CLASS_EQ_FIELDS`.
fn class_eq_from_pb(eq: i32, fields: Vec<String>) -> ClassEq {
    match pb::ClassEq::try_from(eq) {
        Ok(pb::ClassEq::Identity) => ClassEq::Identity,
        Ok(pb::ClassEq::Fields) => ClassEq::Fields(fields),
        Ok(pb::ClassEq::Custom) | Err(_) => ClassEq::Custom,
    }
}

/// Reads a `Type`'s `hash` rule, as [`class_eq_from_pb`] reads `eq`.
fn class_hash_from_pb(hash: i32, fields: Vec<String>) -> ClassHash {
    match pb::ClassHash::try_from(hash) {
        Ok(pb::ClassHash::Identity) => ClassHash::Identity,
        Ok(pb::ClassHash::Fields) => ClassHash::Fields(fields),
        Ok(pb::ClassHash::Unhashable) => ClassHash::Unhashable,
        Ok(pb::ClassHash::Custom) | Err(_) => ClassHash::Custom,
    }
}

/// Encodes a `BigInt` as sign + big-endian magnitude.
fn bigint_to_proto(bi: &BigInt) -> pb::BigInt {
    let (sign, magnitude) = bi.to_bytes_be();
    pb::BigInt {
        negative: sign == Sign::Minus,
        magnitude: magnitude.into(),
    }
}

/// Decodes sign + big-endian magnitude back to a `BigInt`.
///
/// An all-zero/empty magnitude decodes to zero regardless of the sign flag —
/// `BigInt` normalizes the sign of zero, so no invalid state is possible.
fn bigint_from_proto(mut bi: pb::BigInt) -> Result<BigInt, DecodeError> {
    let sign = if bi.negative { Sign::Minus } else { Sign::Plus };
    // Avoid num-bigint's temporary reversed copy and shrinking allocation for zero padding.
    bi.magnitude.reverse();
    let len = bi.magnitude.iter().rposition(|&byte| byte != 0).map_or(0, |i| i + 1);
    bi.magnitude.truncate(len);
    if len > 0 {
        // Cover rounding to 32- or 64-bit limbs and Vec's minimum capacity.
        decode_budget::charge((len.div_ceil(8) * 8).max(32))?;
    }
    Ok(BigInt::from_bytes_le(sign, &bi.magnitude))
}

fn date_to_proto(d: &MontyDate) -> pb::Date {
    pb::Date {
        year: d.year,
        month: u32::from(d.month),
        day: u32::from(d.day),
    }
}

fn date_from_proto(d: &pb::Date) -> Result<MontyDate, ProtoConvertError> {
    let (year, month, day) = date_fields(d.year, d.month, d.day, ["Date.year", "Date.month", "Date.day"])?;
    Ok(MontyDate { year, month, day })
}

fn datetime_from_proto(dt: pb::DateTime) -> Result<MontyDateTime, ProtoConvertError> {
    if dt.offset_seconds.is_none() && dt.timezone_name.is_some() {
        return Err(ProtoConvertError::InvalidValue {
            field: "DateTime.timezone_name",
            reason: "timezone_name requires offset_seconds".to_owned(),
        });
    }
    let (year, month, day) = date_fields(
        dt.year,
        dt.month,
        dt.day,
        ["DateTime.year", "DateTime.month", "DateTime.day"],
    )?;
    Ok(MontyDateTime {
        year,
        month,
        day,
        hour: ranged_u8(dt.hour, 0..=23, "DateTime.hour")?,
        minute: ranged_u8(dt.minute, 0..=59, "DateTime.minute")?,
        second: ranged_u8(dt.second, 0..=59, "DateTime.second")?,
        microsecond: bounded(dt.microsecond, 999_999, "DateTime.microsecond")?,
        offset_seconds: dt
            .offset_seconds
            .map(|offset| timezone_offset(offset, "DateTime.offset_seconds"))
            .transpose()?,
        timezone_name: dt.timezone_name,
    })
}

fn time_from_proto(t: pb::Time) -> Result<MontyTime, ProtoConvertError> {
    if t.offset_seconds.is_none() && t.timezone_name.is_some() {
        return Err(ProtoConvertError::InvalidValue {
            field: "Time.timezone_name",
            reason: "timezone_name requires offset_seconds".to_owned(),
        });
    }
    Ok(MontyTime {
        hour: ranged_u8(t.hour, 0..=23, "Time.hour")?,
        minute: ranged_u8(t.minute, 0..=59, "Time.minute")?,
        second: ranged_u8(t.second, 0..=59, "Time.second")?,
        microsecond: bounded(t.microsecond, 999_999, "Time.microsecond")?,
        offset_seconds: t
            .offset_seconds
            .map(|offset| timezone_offset(offset, "Time.offset_seconds"))
            .transpose()?,
        timezone_name: t.timezone_name,
        fold: ranged_u8(t.fold, 0..=1, "Time.fold")?,
    })
}

fn complex_to_proto(c: &MontyComplex) -> pb::Complex {
    pb::Complex {
        real: Some(c.real),
        imag: Some(c.imag),
    }
}

/// Both parts are `optional` only so that `-0.0` survives the wire; a frame
/// leaving one out is malformed.
fn complex_from_proto(c: &pb::Complex) -> Result<MontyComplex, ProtoConvertError> {
    Ok(MontyComplex {
        real: c.real.ok_or(ProtoConvertError::MissingField("Complex.real"))?,
        imag: c.imag.ok_or(ProtoConvertError::MissingField("Complex.imag"))?,
    })
}

fn timedelta_to_proto(td: &MontyTimeDelta) -> pb::TimeDelta {
    pb::TimeDelta {
        days: td.days,
        seconds: td.seconds,
        microseconds: td.microseconds,
    }
}

fn timedelta_from_proto(td: &pb::TimeDelta) -> Result<MontyTimeDelta, ProtoConvertError> {
    Ok(MontyTimeDelta {
        days: td.days,
        // out-of-range components would violate `MontyTimeDelta`'s
        // documented normalization invariants and corrupt arithmetic
        // and formatting once inside the sandbox
        seconds: normalized(td.seconds, 86_400, "TimeDelta.seconds")?,
        microseconds: normalized(td.microseconds, 1_000_000, "TimeDelta.microseconds")?,
    })
}

/// Validates wire year/month/day fields against the invariants documented on
/// `MontyDate`/`MontyDateTime` (year 1..=9999, month 1..=12, day valid for the
/// month/year). The wire is untrusted, and an out-of-range date would corrupt
/// comparison, arithmetic, and formatting once inside the sandbox.
/// `fields` names the year/month/day wire fields for error messages.
fn date_fields(year: i32, month: u32, day: u32, fields: [&'static str; 3]) -> Result<(i32, u8, u8), ProtoConvertError> {
    let [year_field, month_field, day_field] = fields;
    if !(1..=9999).contains(&year) {
        return Err(ProtoConvertError::InvalidValue {
            field: year_field,
            reason: format!("{year} is outside the range 1..=9999"),
        });
    }
    let month = ranged_u8(month, 1..=12, month_field)?;
    let day = ranged_u8(day, 1..=u32::from(days_in_month(year, month)), day_field)?;
    Ok((year, month, day))
}

/// Days in a Gregorian month; `month` must already be validated to 1..=12.
fn days_in_month(year: i32, month: u8) -> u8 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Checks a wire `u32` against an inclusive range and narrows it to `u8`.
fn ranged_u8(value: u32, range: RangeInclusive<u32>, field: &'static str) -> Result<u8, ProtoConvertError> {
    if range.contains(&value) {
        Ok(u8::try_from(value).expect("range bounds fit in u8"))
    } else {
        Err(ProtoConvertError::InvalidValue {
            field,
            reason: format!("{value} is outside the range {}..={}", range.start(), range.end()),
        })
    }
}

/// Checks a wire UTC offset against the range `datetime.timezone`
/// accepts, so a forged offset names its own field here rather than surfacing as
/// a generic bad value when the sandbox-side constructor rejects it.
fn timezone_offset(offset: i32, field: &'static str) -> Result<i32, ProtoConvertError> {
    if (MIN_TIMEZONE_OFFSET_SECONDS..=MAX_TIMEZONE_OFFSET_SECONDS).contains(&offset) {
        Ok(offset)
    } else {
        Err(ProtoConvertError::InvalidValue {
            field,
            reason: format!(
                "{offset} is outside the range {MIN_TIMEZONE_OFFSET_SECONDS}..={MAX_TIMEZONE_OFFSET_SECONDS}"
            ),
        })
    }
}

/// Checks a wire `i32` against the half-open normalized range `0..max`.
fn normalized(value: i32, max: i32, field: &'static str) -> Result<i32, ProtoConvertError> {
    if (0..max).contains(&value) {
        Ok(value)
    } else {
        Err(ProtoConvertError::InvalidValue {
            field,
            reason: format!("{value} is outside the normalized range 0..{max}"),
        })
    }
}

/// Checks a wire `u32` against an inclusive upper bound.
fn bounded(value: u32, max: u32, field: &'static str) -> Result<u32, ProtoConvertError> {
    if value <= max {
        Ok(value)
    } else {
        Err(ProtoConvertError::InvalidValue {
            field,
            reason: format!("{value} exceeds maximum {max}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::DEFAULT_MAX_DECODE_BYTES;

    fn arena_with_nodes(nodes: Vec<MontyNode>) -> WireArena {
        WireArena::from(MontyGraph::from_nodes(nodes).expect("valid arena"))
    }

    #[test]
    fn direct_decode_handles_multibyte_varint_indexes_and_pairs() {
        // Exercise 1-, 2-, 3-, and 4-byte varint node IDs across List, Set, FrozenSet, and Dict.
        let mut nodes = Vec::with_capacity(70_010);
        for i in 0..70_000i32 {
            nodes.push(MontyNode::Int(i64::from(i - 35_000)));
        }
        let small_id = NodeId(5);
        let two_byte_id = NodeId(300);
        let three_byte_id = NodeId(25_000);
        let four_byte_id = NodeId(69_999);
        nodes.push(MontyNode::List(vec![
            small_id,
            two_byte_id,
            three_byte_id,
            four_byte_id,
        ]));
        nodes.push(MontyNode::Set(vec![small_id, two_byte_id, three_byte_id, four_byte_id]));
        nodes.push(MontyNode::FrozenSet(vec![
            four_byte_id,
            three_byte_id,
            two_byte_id,
            small_id,
        ]));
        nodes.push(MontyNode::Dict(vec![
            (small_id, four_byte_id),
            (two_byte_id, three_byte_id),
            (three_byte_id, two_byte_id),
            (four_byte_id, small_id),
            (NodeId(16_384), NodeId(16_385)),
        ]));
        nodes.push(MontyNode::Float(3.5));
        nodes.push(MontyNode::Bytes(b"hello".to_vec()));
        nodes.push(MontyNode::Bool(true));
        nodes.push(MontyNode::None);
        nodes.push(MontyNode::Ellipsis);
        nodes.push(MontyNode::NotImplemented);

        let original = arena_with_nodes(nodes);
        let bytes = original.encode_to_vec();
        let decoded =
            decode_budget::with_decode_budget(DEFAULT_MAX_DECODE_BYTES, || WireArena::decode(bytes.as_slice()))
                .expect("decode succeeds");
        assert_eq!(decoded, original);
    }

    #[test]
    fn direct_decode_fallbacks_match_prost_for_duplicates_unknowns_and_errors() {
        // NodePair with reversed field order, omitted zero default, duplicate key, and unknown field.
        let mut pair_payload = Vec::new();
        encoding::uint32::encode(2, &42, &mut pair_payload);
        encoding::uint32::encode(99, &7, &mut pair_payload);
        encoding::uint32::encode(1, &9, &mut pair_payload);
        encoding::uint32::encode(1, &11, &mut pair_payload);
        let mut dict_payload = Vec::new();
        dict_payload.extend_from_slice(&[0x0a, 0x00]); // empty NodePair -> omitted defaults (0, 0)
        let mut wrapped_pair = Vec::new();
        wrapped_pair.push(0x0a);
        encode_varint(pair_payload.len() as u64, &mut wrapped_pair);
        wrapped_pair.extend_from_slice(&pair_payload);
        dict_payload.extend_from_slice(&wrapped_pair);
        // Unknown field inside NodePairs
        encoding::uint32::encode(15, &123, &mut dict_payload);

        let mut node_bytes = Vec::new();
        encode_message_key(tag::DICT, dict_payload.len(), &mut node_bytes);
        node_bytes.extend_from_slice(&dict_payload);
        // Duplicate trailing oneof field on MontyNode: last field (`Int(-7)`) must win.
        encoding::sint64::encode(tag::INT, &-7, &mut node_bytes);

        let mut wire = Vec::new();
        encode_uint32(1, 1, &mut wire);
        encode_message_key(2, node_bytes.len(), &mut wire);
        wire.extend_from_slice(&node_bytes);

        let decoded =
            decode_budget::with_decode_budget(DEFAULT_MAX_DECODE_BYTES, || WireArena::decode(wire.as_slice()))
                .expect("multi-field node decodes");
        assert_eq!(decoded.0.len(), 1);
        assert_eq!(decoded.0[0], MontyNode::Int(-7));

        // Verify dict-only payload preserves decoded pairs alongside unknown fields.
        let mut dict_node_bytes = Vec::new();
        encode_message_key(tag::DICT, dict_payload.len(), &mut dict_node_bytes);
        dict_node_bytes.extend_from_slice(&dict_payload);
        let mut dict_wire = Vec::new();
        encode_uint32(1, 1, &mut dict_wire);
        encode_message_key(2, dict_node_bytes.len(), &mut dict_wire);
        dict_wire.extend_from_slice(&dict_node_bytes);
        let decoded_dict =
            decode_budget::with_decode_budget(DEFAULT_MAX_DECODE_BYTES, || WireArena::decode(dict_wire.as_slice()))
                .expect("dict with unknowns decodes");
        assert_eq!(
            decoded_dict.0[0],
            MontyNode::Dict(vec![(NodeId(0), NodeId(0)), (NodeId(11), NodeId(42))])
        );

        // Empty node, truncated float, and invalid UTF-8 string must all error cleanly.
        let bad_float = vec![0x39, 1, 2, 3];
        let bad_utf8 = vec![0x42, 2, 0xff, 0xfe];
        for bad in [vec![], bad_float, bad_utf8] {
            let mut frame = Vec::new();
            encode_message_key(2, bad.len(), &mut frame);
            frame.extend_from_slice(&bad);
            assert!(WireArena::decode(frame.as_slice()).is_err());
        }
    }
}

#[cfg(test)]
mod fragmented_buf_tests {
    use std::{collections::VecDeque, slice};

    use bytes::Buf;

    use super::*;

    struct OneByteChunks<'a>(VecDeque<&'a [u8]>);

    impl Buf for OneByteChunks<'_> {
        fn remaining(&self) -> usize {
            self.0.len()
        }

        fn chunk(&self) -> &[u8] {
            self.0.front().copied().unwrap_or(&[])
        }

        fn advance(&mut self, cnt: usize) {
            for _ in 0..cnt {
                self.0.pop_front();
            }
        }
    }

    #[test]
    fn fragmented_buf_splits_multi_byte_node_length_varint() {
        let mut graph = MontyGraph::new();
        let payload: Vec<u8> = (0..200u8).collect();
        graph.push(MontyNode::Bytes(payload.clone()));
        let arena = WireArena::new(graph);
        let encoded = arena.encode_to_vec();

        let nodes_tag_pos = encoded
            .iter()
            .position(|&b| b == 0x12)
            .expect("arena must contain nodes field");
        assert!(
            encoded[nodes_tag_pos + 1] >= 0x80,
            "expected multi-byte node length varint"
        );

        let mut fragmented = OneByteChunks(encoded.iter().map(slice::from_ref).collect());
        let decoded = decode_budget::with_decode_budget(64 * 1024, || WireArena::decode(&mut fragmented))
            .expect("fragmented Buf splitting node length varint must decode");
        let out = decoded.into_graph().expect("valid graph");
        assert_eq!(*out.node(NodeId(0)), MontyNode::Bytes(payload));
    }
}
