//! Implementation of the sum() builtin function.

use std::mem;

use smallvec::smallvec;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext},
    py_value::PyValue,
    types::{Complex, PyTrait, Tuple, Type},
    value::Value,
};

/// Argument shape for `sum(iterable, /, start=0)` — Argument Clinic in
/// CPython, so `start` is keyword-capable while `iterable` is positional-only.
/// `at_most_total` reproduces `_PyArg_UnpackKeywords`' total pre-count
/// (`sum() takes at most 2 arguments (3 given)`).
#[derive(FromArgs)]
#[from_args(name = "sum", at_most_total)]
struct SumArgs {
    #[from_args(pos_only)]
    iterable: Value,
    #[from_args(default = Value::Int(0))]
    start: Value,
}

/// Implementation of the sum() builtin function.
///
/// Sums the items of an iterable from left to right with an optional start value.
/// The default start value is 0. Str and bytes start values are explicitly
/// rejected, pointing at `''.join(seq)` / `b''.join(seq)` instead.
pub fn builtin_sum(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let SumArgs { iterable, start } = SumArgs::from_args(args, vm)?;
    if iterable.py_type(vm).is_sync_iterable() {
        return sum_sync(vm, iterable, start).map(CallResult::Value);
    }
    // A bad start must raise only after acquiring the iterator. For valid starts,
    // a for loop acquires it exactly once and advances it directly in the VM.
    let invalid_start = rejected_start(&start, vm).is_some();
    vm.call_frozen_exact(
        FrozenFunction::Sum,
        [
            iterable,
            start,
            Value::Bool(invalid_start),
            Value::from(Type::Iterator),
            Value::from(FrozenFunctions::SumStart),
            Value::from(FrozenFunctions::SumPush),
            Value::from(FrozenFunctions::SumFinish),
        ],
    )
}

fn sum_sync(vm: &mut VM<'_>, iterable: Value, start: Value) -> RunResult<Value> {
    defer_drop_mut!(start, vm);

    let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iter, vm);
    let mut iter = iter.read(vm);

    validate_start(start, vm)?;
    // Take the start value out of its guard (dropping `None` is a no-op).
    let accumulator = mem::replace(start, Value::None);

    // DropGuard for accumulator: on success we extract it via into_inner(),
    // on any error path it's dropped automatically
    let mut acc_guard = DropGuard::new(accumulator, vm);
    let (accumulator, vm) = acc_guard.as_parts_mut();

    let mut phase = Phase::start(accumulator, vm);
    while let Some(item) = iter.py_next(vm)? {
        defer_drop!(item, vm);
        add_item(accumulator, &mut phase, item, vm)?;
    }
    phase.store(accumulator, vm);

    Ok(acc_guard.into_inner())
}

fn rejected_start(start: &Value, vm: &VM<'_>) -> Option<(&'static str, &'static str)> {
    match start.py_type(vm).native() {
        Some(Type::Str) => Some(("strings", "''")),
        Some(Type::ByteArray) => Some(("bytearray", "b''")),
        Some(Type::Bytes) => Some(("bytes", "b''")),
        _ => None,
    }
}

fn validate_start(start: &Value, vm: &VM<'_>) -> RunResult<()> {
    if let Some((kind, join)) = rejected_start(start, vm) {
        return Err(ExcType::type_error_sum_start(kind, join));
    }
    Ok(())
}

fn add_item(total: &mut Value, phase: &mut Phase, item: &Value, vm: &mut VM<'_>) -> RunResult<()> {
    if !phase.add(item, vm)? {
        phase.store(total, vm);
        let next = total.py_add(item, vm)?;
        mem::replace(total, next).drop_with(vm);
        *phase = phase.next(item, total, vm);
    }
    Ok(())
}

pub(crate) const SOURCE: &str = r"
def __monty_sum(iterable, start, invalid_start, iter_, begin, push, finish):
    if invalid_start:
        iter_(iterable)
    state = begin(start)
    for item in iterable:
        state = push(state, item)
    return finish(state)
";

/// Packs the native compensated accumulator into ordinary VM values for snapshots.
fn pack(total: Value, phase: Phase, vm: &VM<'_>) -> Value {
    let fields = match phase {
        // The integer itself is the entire state until we need compensation or generic addition.
        Phase::Int => return total,
        Phase::Generic => smallvec![total, Value::Int(1)],
        Phase::Float(real) => smallvec![total, Value::Float(real.hi), Value::Float(real.lo)],
        Phase::Complex(real, imag) => smallvec![
            total,
            Value::Float(real.hi),
            Value::Float(real.lo),
            Value::Float(imag.hi),
            Value::Float(imag.lo),
        ],
    };
    Tuple::allocate(fields, vm.heap)
}

fn unpack(state: &Value, vm: &VM<'_>) -> (Value, Phase) {
    if let Value::Int(n) = state {
        return (Value::Int(*n), Phase::Int);
    }
    let fields = state.get_as::<Tuple>(vm.heap).expect("sum state is a tuple").as_slice();
    let phase = match &fields[1..] {
        [Value::Int(0)] => Phase::Int,
        [Value::Int(1)] => Phase::Generic,
        [Value::Float(hi), Value::Float(lo)] => Phase::Float(CompensatedSum { hi: *hi, lo: *lo }),
        [
            Value::Float(re),
            Value::Float(re_lo),
            Value::Float(im),
            Value::Float(im_lo),
        ] => Phase::Complex(
            CompensatedSum { hi: *re, lo: *re_lo },
            CompensatedSum { hi: *im, lo: *im_lo },
        ),
        _ => unreachable!("sum state has a known phase"),
    };
    (fields[0].clone_with_heap(vm), phase)
}

pub(crate) fn start(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let total = args.get_one_arg("sum_start", vm.heap)?;
    let mut total = DropGuard::new(total, vm);
    let (value, vm) = total.as_parts();
    validate_start(value, vm)?;
    let phase = Phase::start(value, vm);
    let (value, vm) = total.into_parts();
    Ok(pack(value, phase, vm))
}

pub(crate) fn push(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    if let ArgValues::Two(Value::Int(a), Value::Int(b)) = &args
        && let Some(sum) = a.checked_add(*b)
    {
        args.drop_with(vm);
        return Ok(Value::Int(sum));
    }
    let (state, item) = args.get_two_args("sum_push", vm.heap)?;
    defer_drop!(state, vm);
    defer_drop!(item, vm);
    let (total, mut phase) = unpack(state, vm);
    let mut total = DropGuard::new(total, vm);
    let (value, vm) = total.as_parts_mut();
    add_item(value, &mut phase, item, vm)?;
    let (total, vm) = total.into_parts();
    Ok(pack(total, phase, vm))
}

pub(crate) fn finish(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let state = args.get_one_arg("sum_finish", vm.heap)?;
    defer_drop!(state, vm);
    let (mut value, phase) = unpack(state, vm);
    phase.store(&mut value, vm);
    Ok(value)
}

/// CPython's fast paths through `sum()`, in the order it tries them.
///
/// The float and complex paths keep a compensated running total instead of
/// adding item by item, so `sum([0.1] * 10) == 1.0`. Once an item doesn't fit
/// a path, the total is stored and the sum moves on to a later path for good.
#[derive(Clone, Copy)]
enum Phase {
    /// The total is an int and every item so far was an int or bool.
    Int,
    Float(CompensatedSum),
    Complex(CompensatedSum, CompensatedSum),
    /// Plain `+` from here on.
    Generic,
}

impl Phase {
    fn start(total: &Value, vm: &VM<'_>) -> Self {
        match total {
            Value::Int(_) => Self::Int,
            _ => Self::float_onwards(total, vm),
        }
    }

    fn float_onwards(total: &Value, vm: &VM<'_>) -> Self {
        match total {
            Value::Float(x) => Self::Float(CompensatedSum::new(*x)),
            _ => Self::complex_onwards(total, vm),
        }
    }

    fn complex_onwards(total: &Value, vm: &VM<'_>) -> Self {
        match total.py_value(vm) {
            PyValue::Complex(z) => {
                let z = z.get(vm.heap);
                Self::Complex(CompensatedSum::new(z.real), CompensatedSum::new(z.imag))
            }
            _ => Self::Generic,
        }
    }

    /// Adds `item` to a compensated total, or returns `false` if it doesn't fit this path.
    fn add(&mut self, item: &Value, vm: &VM<'_>) -> RunResult<bool> {
        if matches!(self, Self::Int | Self::Generic) {
            return Ok(false);
        }
        match (self, item.py_value(vm)) {
            (Self::Float(real) | Self::Complex(real, _), PyValue::Float(x)) => real.add(x),
            (Self::Float(real) | Self::Complex(real, _), PyValue::Int(i)) => real.add(i.to_f64_checked(vm)?),
            (Self::Float(real) | Self::Complex(real, _), PyValue::Bool(b)) => real.add(f64::from(b)),
            (Self::Complex(real, imag), PyValue::Complex(z)) => {
                let z = z.get(vm.heap);
                real.add(z.real);
                imag.add(z.imag);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Writes a compensated total back into `total`.
    fn store(&self, total: &mut Value, vm: &mut VM<'_>) {
        let value = match self {
            Self::Float(real) => Value::Float(real.value()),
            Self::Complex(real, imag) => Complex::new(real.value(), imag.value()).into_value(vm.heap),
            Self::Int | Self::Generic => return,
        };
        mem::replace(total, value).drop_with(vm);
    }

    /// The path to take after `item` was added to `total` with plain `+`.
    fn next(self, item: &Value, total: &Value, vm: &VM<'_>) -> Self {
        match self {
            Self::Int if matches!(item, Value::Int(_) | Value::Bool(_)) && matches!(total, Value::Int(_)) => Self::Int,
            Self::Int => Self::float_onwards(total, vm),
            Self::Float(_) => Self::complex_onwards(total, vm),
            Self::Complex(..) | Self::Generic => Self::Generic,
        }
    }
}

/// A float total with Neumaier compensation, CPython's `CompensatedSum`.
#[derive(Clone, Copy)]
struct CompensatedSum {
    hi: f64,
    lo: f64,
}

impl CompensatedSum {
    fn new(x: f64) -> Self {
        Self { hi: x, lo: 0.0 }
    }

    fn add(&mut self, x: f64) {
        let t = self.hi + x;
        self.lo += if self.hi.abs() >= x.abs() {
            (self.hi - t) + x
        } else {
            (x - t) + self.hi
        };
        self.hi = t;
    }

    /// Skips a zero or non-finite compensation, so `-0.0` keeps its sign and
    /// an overflowed total doesn't turn into `nan`.
    fn value(self) -> f64 {
        if self.lo != 0.0 && self.lo.is_finite() {
            self.hi + self.lo
        } else {
            self.hi
        }
    }
}
