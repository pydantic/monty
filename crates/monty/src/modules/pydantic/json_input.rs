//! [`Input`] for a JSON document streamed from a `Jiter`: pydantic-core's
//! JSON-mode coercions (`input/input_json.rs`) applied token by token, so a
//! document costs its output and never an intermediate tree.
//!
//! One parser, in a `RefCell`, serves every input of a document. An input is
//! the token the parser stood on plus a copy of the parser at that point
//! (`Jiter::clone` is a few words; it shares the data and starts an empty
//! tape). A validator consumes its token through `scalar`, or by iterating a
//! container, whose keys are read once into string values (inline for the
//! short keys fields have); a validator that then needs the whole input back (an error
//! report, an `Any`) rewinds to the copy and reads the token again. A union
//! member runs from a checkpoint that `attempt` restores on failure, and a
//! container item a failed member left unread is skipped when the item is
//! finished, so the parser always moves on to the next item.

use std::cell::RefCell;

use jiter::{Jiter, JiterError, JiterErrorType, JsonErrorType, NumberAny, NumberInt, Peek};
use monty_types::{ResourceTracker, ValidationInputType};

use crate::{
    bytecode::VM,
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapId},
    modules::{
        json::load::{JsonLoadError, materialize_json_value},
        pydantic::{
            catalogue::ErrorType,
            coerce::{
                bigint_value, bytes_as_date, bytes_as_timedelta, datetime_value, float_as_datetime, float_as_duration,
                float_as_int, float_as_time, int_as_bool, int_as_datetime, int_as_duration, int_as_time,
                parse_datetime, parse_time, str_as_bool, str_as_float, str_as_int, time_value,
            },
            errors::{ValError, ValResult},
            input::{ArgumentsShape, Input, InputKind, Mapping, Match, SeqKind, Sequence},
        },
    },
    types::{
        Bytes,
        decimal::{self as decimal_type, py as py_decimal},
    },
    value::Value,
};

/// The parser a document's inputs share.
pub(crate) type JsonParser<'j> = RefCell<Jiter<'j>>;

/// The nesting pydantic's JSON parser allows: a non-empty container this
/// deep is `recursion limit exceeded`, reported at its first item as `jiter`
/// reports it.
const RECURSION_LIMIT: usize = 200;

/// One JSON value under validation.
pub(crate) enum JsonInput<'j, 'a> {
    /// A token of the document.
    Token {
        parser: &'a JsonParser<'j>,
        peek: Peek,
        /// The parser at the token's first byte, to read the token again.
        start: Jiter<'j>,
        /// Containers enclosing the token.
        depth: usize,
    },
    /// An object key, read as a string value; an OWNED reference, released by
    /// [`Mapping::finish_entry`]. `strict` does not apply to keys.
    Key(Value),
}

/// A consumed scalar token, or the text of a key.
enum Scalar {
    Null,
    Bool(bool),
    Int(NumberInt),
    Float(f64),
    Str(String),
}

/// What [`JsonInput::scalar_with`] read: a string token or key through the
/// reader, or any other scalar.
enum Read<R> {
    Text(R),
    Scalar(Scalar),
}

impl<'j, 'a> JsonInput<'j, 'a> {
    /// The document's root: the first token of `parser`.
    pub(crate) fn root(parser: &'a JsonParser<'j>) -> Result<Self, JiterError> {
        Self::at(parser, 0)
    }

    /// Consumes whatever of the document is left: the root itself if no
    /// validator read it, then the trailing input, which must be empty.
    pub(crate) fn finish(&mut self, vm: &VM<'_>) -> ValResult<()> {
        self.skip_unread(vm)?;
        match self {
            Self::Token { parser, .. } => parser.borrow_mut().finish().map_err(ValError::Json),
            Self::Key(_) => Ok(()),
        }
    }

    /// The token the parser stands on, `depth` containers down.
    fn at(parser: &'a JsonParser<'j>, depth: usize) -> Result<Self, JiterError> {
        let mut jiter = parser.borrow_mut();
        let peek = jiter.peek()?;
        Ok(Self::Token {
            parser,
            peek,
            start: jiter.clone(),
            depth,
        })
    }

    /// Whether the token has been read past.
    fn consumed(&self) -> bool {
        match self {
            Self::Token { parser, start, .. } => parser.borrow().current_index() != start.current_index(),
            Self::Key(_) => true,
        }
    }

    /// Puts the parser back on the token's first byte.
    fn rewind(&self) {
        if let Self::Token { parser, start, .. } = self {
            *parser.borrow_mut() = start.clone();
        }
    }

    /// Skips the token if no validator consumed it.
    fn skip_unread(&mut self, vm: &VM<'_>) -> ValResult<()> {
        let unread = !self.consumed();
        match self {
            Self::Token {
                parser, peek, depth, ..
            } if unread => skip(&mut parser.borrow_mut(), *peek, *depth, vm.heap.tracker(), &mut 0),
            _ => Ok(()),
        }
    }

    /// Consumes a scalar token, or reads a key; `None` leaves an array or
    /// object where it is. Reading starts from the token's first byte, so a
    /// fallback can read a token another coercion consumed.
    fn scalar(&mut self, vm: &VM<'_>) -> ValResult<Option<Scalar>> {
        Ok(self.scalar_with(vm, str::to_owned)?.map(|read| match read {
            Read::Text(text) => Scalar::Str(text),
            Read::Scalar(scalar) => scalar,
        }))
    }

    /// [`scalar`](Self::scalar) with a string lent to `on_text` rather than
    /// copied, for coercions that parse it or allocate it straight into the heap.
    fn scalar_with<R>(&mut self, vm: &VM<'_>, on_text: impl FnOnce(&str) -> R) -> ValResult<Option<Read<R>>> {
        self.rewind();
        match self {
            Self::Key(key) => Ok(Some(Read::Text(on_text(key.as_str(vm).expect("a key is a string"))))),
            Self::Token { parser, peek, .. } => {
                let mut jiter = parser.borrow_mut();
                let read = match *peek {
                    Peek::Null => {
                        jiter.known_null().map_err(ValError::Json)?;
                        Read::Scalar(Scalar::Null)
                    }
                    Peek::True | Peek::False => {
                        Read::Scalar(Scalar::Bool(jiter.known_bool(*peek).map_err(ValError::Json)?))
                    }
                    Peek::String => Read::Text(on_text(jiter.known_str().map_err(ValError::Json)?)),
                    Peek::Array | Peek::Object => return Ok(None),
                    _ => Read::Scalar(match jiter.known_number(*peek).map_err(ValError::Json)? {
                        NumberAny::Int(int) => Scalar::Int(int),
                        NumberAny::Float(float) => Scalar::Float(float),
                    }),
                };
                Ok(Some(read))
            }
        }
    }

    /// `strict` as it applies to this input: never to a key, which is text
    /// whatever the schema says.
    fn strict(&self, strict: bool) -> bool {
        strict && matches!(self, Self::Token { .. })
    }

    /// A coercion's result as a validation result: the error reads the
    /// token again as its input.
    fn outcome<T>(&mut self, result: Result<Match<T>, ErrorType>, vm: &mut VM<'_>) -> ValResult<Match<T>> {
        match result {
            Ok(matched) => Ok(matched),
            // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
            Err(error_type) => self.error(error_type, vm),
        }
    }

    /// A token as a sequence or mapping cursor over its items, or
    /// `error_type` for any other token.
    fn container<C>(
        &mut self,
        wanted: Peek,
        error_type: ErrorType,
        make: impl FnOnce(&'a JsonParser<'j>, usize) -> C,
        vm: &mut VM<'_>,
    ) -> ValResult<C> {
        self.rewind();
        match self {
            Self::Token {
                parser, peek, depth, ..
            } if *peek == wanted => Ok(make(parser, *depth + 1)),
            // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
            _ => self.error(error_type, vm),
        }
    }

    /// The first item of a container at the recursion limit is where
    /// `jiter` gives up on the document.
    fn check_depth(&self) -> Result<(), JiterError> {
        match self {
            Self::Token { start, depth, .. } => check_depth(*depth, start.current_index()),
            Self::Key(_) => Ok(()),
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for JsonInput<'_, '_> {
    fn drop_with(self, ctx: &mut C) {
        if let Self::Key(key) = self {
            key.drop_with(ctx);
        }
        // drop-lint: ignore drop JsonInput<'_, '_> -- TODO: triage
    }
}

/// `recursion limit exceeded` at `index` for a token `depth` containers down
/// past [`RECURSION_LIMIT`].
fn check_depth(depth: usize, index: usize) -> Result<(), JiterError> {
    if depth > RECURSION_LIMIT {
        Err(JiterError {
            error_type: JiterErrorType::JsonError(JsonErrorType::RecursionLimitExceeded),
            index,
        })
    } else {
        Ok(())
    }
}

/// Skips the token `peek`, `depth` containers down, without building it.
/// `Jiter::known_skip` counts nesting from the token it starts at, so it
/// only skips scalars here and containers are walked to apply the document's limit.
fn skip(
    jiter: &mut Jiter<'_>,
    peek: Peek,
    depth: usize,
    tracker: &ResourceTracker,
    steps: &mut usize,
) -> ValResult<()> {
    *steps += 1;
    tracker.check_time_every(*steps)?;
    check_depth(depth, jiter.current_index()).map_err(ValError::Json)?;
    match peek {
        Peek::Array => {
            let mut next = jiter.known_array().map_err(ValError::Json)?;
            while let Some(item) = next {
                skip(jiter, item, depth + 1, tracker, steps)?;
                next = jiter.array_step().map_err(ValError::Json)?;
            }
            Ok(())
        }
        Peek::Object => {
            let mut entry = jiter.known_object().map_err(ValError::Json)?.is_some();
            while entry {
                let value = jiter.peek().map_err(ValError::Json)?;
                skip(jiter, value, depth + 1, tracker, steps)?;
                entry = jiter.next_key().map_err(ValError::Json)?.is_some();
            }
            Ok(())
        }
        _ => jiter.known_skip(peek).map_err(ValError::Json),
    }
}

/// A loader failure as a validation failure.
fn load_failure(err: JsonLoadError) -> ValError {
    match err {
        JsonLoadError::Parse(err) => ValError::Json(err),
        JsonLoadError::Run(err) => ValError::Run(err),
    }
}

impl<'j, 'a> Input for JsonInput<'j, 'a> {
    type Seq = JsonSequence<'j, 'a>;
    type Map = JsonMapping<'j, 'a>;

    const INPUT_TYPE: ValidationInputType = ValidationInputType::Json;

    /// The token as a value, read from its first byte: the parser is left
    /// after the token however much of it a validator had consumed.
    fn to_value(&mut self, vm: &mut VM<'_>) -> ValResult<Value> {
        self.rewind();
        match self {
            Self::Token {
                parser, peek, depth, ..
            } => materialize_json_value(*peek, &mut parser.borrow_mut(), *depth, vm).map_err(load_failure),
            Self::Key(key) => Ok(key.clone_with_heap(vm.heap)),
        }
    }

    fn is_none(&self) -> bool {
        matches!(self, Self::Token { peek: Peek::Null, .. })
    }

    fn validate_bool(&mut self, strict: bool, vm: &mut VM<'_>) -> ValResult<Match<bool>> {
        let strict = self.strict(strict);
        let result = match self.scalar(vm)? {
            Some(Scalar::Bool(b)) => Ok(Match::exact(b)),
            Some(Scalar::Str(text)) if !strict => str_as_bool(&text).map(Match::lax),
            Some(Scalar::Int(NumberInt::Int(int))) if !strict => int_as_bool(int).map(Match::lax),
            Some(Scalar::Float(float)) if !strict => match float_as_int(float) {
                Ok(int) => int_as_bool(int).map(Match::lax),
                Err(_) => Err(ErrorType::BoolType {}),
            },
            _ => Err(ErrorType::BoolType {}),
        };
        self.outcome(result, vm)
    }

    fn validate_int(&mut self, strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let strict = self.strict(strict);
        let result = match self.scalar(vm)? {
            Some(Scalar::Int(NumberInt::Int(int))) => Ok(Match::exact(Value::Int(int))),
            Some(Scalar::Int(NumberInt::BigInt(big))) => Ok(Match::exact(bigint_value(big, vm.heap))),
            Some(Scalar::Bool(b)) if !strict => Ok(Match::lax(Value::Int(i64::from(b)))),
            Some(Scalar::Float(float)) if !strict => float_as_int(float).map(|int| Match::lax(Value::Int(int))),
            Some(Scalar::Str(text)) if !strict => str_as_int(&text, vm.heap).map(Match::lax),
            _ => Err(ErrorType::IntType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_float(&mut self, strict: bool, vm: &mut VM<'_>) -> ValResult<Match<f64>> {
        let strict = self.strict(strict);
        let result = match self.scalar(vm)? {
            Some(Scalar::Float(float)) => Ok(Match::exact(float)),
            Some(Scalar::Int(int)) => Ok(Match::strict(f64::from(int))),
            Some(Scalar::Bool(b)) if !strict => Ok(Match::lax(if b { 1.0 } else { 0.0 })),
            Some(Scalar::Str(text)) if !strict => str_as_float(&text).map(Match::lax),
            _ => Err(ErrorType::FloatType {}),
        };
        self.outcome(result, vm)
    }

    /// A JSON string is a strict, not exact, match: in JSON text is also how
    /// dates and the like are written, so `str` must not win a union outright.
    fn validate_str(&mut self, _strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let result = match self.scalar_with(vm, |text| Value::from_str(text, vm.heap))? {
            Some(Read::Text(value)) => Ok(Match::strict(value)),
            _ => Err(ErrorType::StringType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_bytes(&mut self, _strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let result = match self.scalar_with(vm, |text| Bytes::allocate(text.as_bytes().to_vec(), vm.heap))? {
            Some(Read::Text(value)) => Ok(Match::strict(value)),
            _ => Err(ErrorType::BytesType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_datetime(&mut self, strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let strict = self.strict(strict);
        let result = match self.scalar_with(vm, |text| parse_datetime(text.as_bytes()))? {
            Some(Read::Text(parsed)) => parsed.and_then(|dt| datetime_value(&dt, vm)).map(Match::strict),
            Some(Read::Scalar(Scalar::Int(NumberInt::Int(int)))) if !strict => {
                int_as_datetime(int, 0, vm).map(Match::lax)
            }
            Some(Read::Scalar(Scalar::Float(float))) if !strict => float_as_datetime(float, vm).map(Match::lax),
            _ => Err(ErrorType::DatetimeType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_date(&mut self, _strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let result = match self.scalar_with(vm, |text| bytes_as_date(text.as_bytes(), vm.heap))? {
            Some(Read::Text(parsed)) => parsed.map(Match::strict),
            _ => Err(ErrorType::DateType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_time(&mut self, strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let strict = self.strict(strict);
        let result = match self.scalar_with(vm, |text| parse_time(text.as_bytes()))? {
            Some(Read::Text(parsed)) => parsed.map(|time| Match::strict(time_value(&time, vm))),
            Some(Read::Scalar(Scalar::Int(NumberInt::Int(int)))) if !strict => int_as_time(int, 0, vm).map(Match::lax),
            Some(Read::Scalar(Scalar::Float(float))) if !strict => float_as_time(float, vm).map(Match::lax),
            _ => Err(ErrorType::TimeType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_timedelta(&mut self, strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let strict = self.strict(strict);
        let result = match self.scalar_with(vm, |text| bytes_as_timedelta(text.as_bytes(), vm.heap))? {
            Some(Read::Text(parsed)) => parsed?.map(Match::strict),
            Some(Read::Scalar(Scalar::Int(NumberInt::Int(int)))) if !strict => {
                int_as_duration(int, vm.heap)?.map(Match::lax)
            }
            Some(Read::Scalar(Scalar::Float(float))) if !strict => float_as_duration(float, vm.heap)?.map(Match::lax),
            _ => Err(ErrorType::TimeDeltaType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    /// Text and numbers parse as decimals; a float goes through its shortest
    /// text, as pydantic-core's `f64::to_string` writes it.
    fn validate_decimal(&mut self, _strict: bool, vm: &mut VM<'_>) -> ValResult<Match<Value>> {
        let text = match self.scalar(vm)? {
            Some(Scalar::Str(text)) => Some(text),
            Some(Scalar::Int(NumberInt::Int(int))) => Some(int.to_string()),
            Some(Scalar::Int(NumberInt::BigInt(big))) => Some(big.to_string()),
            Some(Scalar::Float(float)) => Some(float.to_string()),
            _ => None,
        };
        let result = match text {
            Some(text) => decimal_type::parse::parse_str(&text)
                .map_err(ValError::Run)?
                .map(|decimal| Match::strict(py_decimal::decimal_value(decimal, vm)))
                .map_err(|_| ErrorType::DecimalParsing {}),
            None => Err(ErrorType::DecimalType {}),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        // drop-lint: ignore call std::result::Result<modules::pydantic::input::Match<value::Value>, modules::pydantic::catalogue::ErrorType> -- TODO: triage
        self.outcome(result, vm)
    }

    fn validate_sequence(
        &mut self,
        kind: SeqKind,
        _strict: bool,
        vm: &mut VM<'_>,
    ) -> ValResult<Match<JsonSequence<'j, 'a>>> {
        let error_type = match kind {
            SeqKind::List => ErrorType::ListType {},
            SeqKind::Tuple => ErrorType::TupleType {},
            SeqKind::Set => ErrorType::SetType {},
            SeqKind::FrozenSet => ErrorType::FrozenSetType {},
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        let seq = self.container(Peek::Array, error_type, JsonSequence::new, vm)?;
        Ok(if kind == SeqKind::List {
            Match::exact(seq)
        } else {
            Match::strict(seq)
        })
    }

    fn validate_dict(&mut self, _strict: bool, vm: &mut VM<'_>) -> ValResult<Match<JsonMapping<'j, 'a>>> {
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        self.container(Peek::Object, ErrorType::DictType {}, JsonMapping::new, vm)
            .map(Match::exact)
    }

    fn validate_dataclass_args(&mut self, class_name: &str, vm: &mut VM<'_>) -> ValResult<JsonMapping<'j, 'a>> {
        let error_type = ErrorType::DataclassType {
            class_name: class_name.to_owned(),
        };
        // drop-lint: ignore call &mut JsonInput<'_, '_> -- TODO: triage
        self.container(Peek::Object, error_type, JsonMapping::new, vm)
    }

    fn instance_of(&self, _class_id: HeapId, _vm: &VM<'_>) -> Option<Value> {
        None
    }

    /// Runs `attempt` from the token's first byte, where a failure leaves the
    /// parser, so each union member reads the same tokens.
    fn attempt<R>(
        &mut self,
        vm: &mut VM<'_>,
        attempt: impl FnOnce(&mut Self, &mut VM<'_>) -> ValResult<R>,
    ) -> ValResult<R> {
        self.rewind();
        let result = attempt(self, vm);
        if result.is_err() {
            self.rewind();
        }
        result
    }

    /// Runs `body` with the parser back at the token (a held token was skipped
    /// past), then returns the parser to where the walk had reached.
    fn replay<R>(
        &mut self,
        vm: &mut VM<'_>,
        body: impl FnOnce(&mut Self, &mut VM<'_>) -> ValResult<R>,
    ) -> ValResult<R> {
        let Self::Token { parser, .. } = self else {
            return body(self, vm);
        };
        let parser: &JsonParser<'j> = parser;
        let resume = parser.borrow().clone();
        self.rewind();
        let result = body(self, vm);
        *parser.borrow_mut() = resume;
        result
    }

    fn kind(&self) -> InputKind {
        match self {
            Self::Key(_) => InputKind::Str,
            Self::Token { peek, start, .. } => match *peek {
                Peek::Null => InputKind::Null,
                Peek::True | Peek::False => InputKind::Bool,
                Peek::String => InputKind::Str,
                Peek::Array => InputKind::Array,
                Peek::Object => InputKind::Object,
                // A number is read on a copy of the parser to tell the two kinds apart.
                _ => match start.clone().known_number(*peek) {
                    Ok(NumberAny::Int(_)) => InputKind::Int,
                    Ok(NumberAny::Float(_)) => InputKind::Float,
                    Err(_) => InputKind::Other,
                },
            },
        }
    }

    fn arguments_shape(&self, _vm: &VM<'_>) -> ArgumentsShape {
        match self {
            Self::Token { peek: Peek::Object, .. } => ArgumentsShape::Keywords,
            Self::Token { peek: Peek::Array, .. } => ArgumentsShape::Positional,
            _ => ArgumentsShape::Other,
        }
    }

    fn key_value(&self) -> Option<&Value> {
        match self {
            Self::Key(key) => Some(key),
            Self::Token { .. } => None,
        }
    }

    fn heap_id(&self) -> Option<HeapId> {
        None
    }
}

/// The items of a JSON array, each a token the parser is stepped to.
pub(crate) struct JsonSequence<'j, 'a> {
    parser: &'a JsonParser<'j>,
    /// The items' depth.
    depth: usize,
    started: bool,
    /// A parse or resource error while skipping an unread item, reported by the next step.
    pending: Option<ValError>,
}

impl<'j, 'a> JsonSequence<'j, 'a> {
    fn new(parser: &'a JsonParser<'j>, depth: usize) -> Self {
        Self {
            parser,
            depth,
            started: false,
            pending: None,
        }
    }
}

impl<C> DropWithContext<C> for JsonSequence<'_, '_> {
    // drop-lint: ignore drop JsonSequence<'_, '_> -- TODO: triage
    fn drop_with(self, _ctx: &mut C) {}
}

impl<'j, 'a> Sequence<JsonInput<'j, 'a>> for JsonSequence<'j, 'a> {
    fn len(&self) -> Option<usize> {
        None
    }

    fn next(&mut self, _vm: &mut VM<'_>) -> ValResult<Option<JsonInput<'j, 'a>>> {
        if let Some(err) = self.pending.take() {
            return Err(err);
        }
        let first = !self.started;
        self.started = true;
        let step = {
            let mut jiter = self.parser.borrow_mut();
            if first { jiter.known_array() } else { jiter.array_step() }
        };
        match step.map_err(ValError::Json)? {
            Some(_) => {
                let item = JsonInput::at(self.parser, self.depth).map_err(ValError::Json)?;
                if first {
                    item.check_depth().map_err(ValError::Json)?;
                }
                Ok(Some(item))
                // drop-lint: ignore drop modules::pydantic::json_input::JsonInput<'_, '_> -- TODO: triage
            }
            None => Ok(None),
        }
    }

    fn finish_item(&mut self, mut item: JsonInput<'j, 'a>, vm: &mut VM<'_>) {
        if let Err(err) = item.skip_unread(vm) {
            // drop-lint: ignore drop std::option::Option<modules::pydantic::errors::ValError> -- TODO: triage
            self.pending = Some(err);
        }
        // drop-lint: ignore drop JsonInput<'_, '_> -- TODO: triage
    }
}

/// The entries of a JSON object, keys read as text.
pub(crate) struct JsonMapping<'j, 'a> {
    parser: &'a JsonParser<'j>,
    /// The values' depth.
    depth: usize,
    started: bool,
    /// A parse or resource error while skipping an unread value, reported by the next step.
    pending: Option<ValError>,
}

impl<'j, 'a> JsonMapping<'j, 'a> {
    fn new(parser: &'a JsonParser<'j>, depth: usize) -> Self {
        Self {
            parser,
            depth,
            started: false,
            pending: None,
        }
    }
}

impl<C> DropWithContext<C> for JsonMapping<'_, '_> {
    // drop-lint: ignore drop JsonMapping<'_, '_> -- TODO: triage
    fn drop_with(self, _ctx: &mut C) {}
}

impl<'j, 'a> Mapping<JsonInput<'j, 'a>> for JsonMapping<'j, 'a> {
    fn next(&mut self, vm: &mut VM<'_>) -> ValResult<Option<(JsonInput<'j, 'a>, JsonInput<'j, 'a>)>> {
        if let Some(err) = self.pending.take() {
            return Err(err);
        }
        let first = !self.started;
        self.started = true;
        let key = {
            let mut jiter = self.parser.borrow_mut();
            let key = if first { jiter.known_object() } else { jiter.next_key() };
            key.map(|key| key.map(|key| Value::from_str(key, vm.heap)))
        };
        match key.map_err(ValError::Json)? {
            Some(key) => {
                // Released if the value cannot be positioned; owned by the entry otherwise.
                let key = DropGuard::new(key, vm);
                let value = JsonInput::at(self.parser, self.depth).map_err(ValError::Json)?;
                if first {
                    value.check_depth().map_err(ValError::Json)?;
                }
                Ok(Some((JsonInput::Key(key.into_inner()), value)))
                // drop-lint: ignore drop modules::pydantic::json_input::JsonInput<'_, '_> -- TODO: triage
            }
            None => Ok(None),
        }
    }

    fn finish_entry(&mut self, key: JsonInput<'j, 'a>, mut value: JsonInput<'j, 'a>, vm: &mut VM<'_>) {
        if let JsonInput::Key(key) = key {
            key.drop_with(vm);
        }
        if let Err(err) = value.skip_unread(vm) {
            // drop-lint: ignore drop std::option::Option<modules::pydantic::errors::ValError> -- TODO: triage
            self.pending = Some(err);
        }
        // drop-lint: ignore 2 drop JsonInput<'_, '_> -- TODO: triage
    }

    /// Skips the value, keeping a copy of its token to read again.
    fn hold_entry(&mut self, key: JsonInput<'j, 'a>, value: JsonInput<'j, 'a>, vm: &mut VM<'_>) -> JsonInput<'j, 'a> {
        let held = match &value {
            JsonInput::Token {
                parser,
                peek,
                start,
                depth,
            } => JsonInput::Token {
                parser,
                peek: *peek,
                start: start.clone(),
                depth: *depth,
            },
            JsonInput::Key(key) => JsonInput::Key(key.clone_with_heap(vm.heap)),
        };
        self.finish_entry(key, value, vm);
        held
    }
}
