#![doc = include_str!("../README.md")]

mod array;
mod assign;
mod create;
mod dtype;
mod elementwise;
mod error;
mod fmt;
mod index;
mod layout;
mod reduce;
mod storage;

pub use crate::{
    array::{Array, ArrayBuilder, ArrayView},
    assign::{assign, assign_where},
    create::{arange, filled, linspace},
    dtype::{DType, Scalar},
    elementwise::{BinaryOp, CompareOp, Operand, UnaryOp, binary, binary_in_place, compare, unary},
    error::{Budget, NdError, NdResult},
    fmt::{FormatStyle, format_array},
    index::{IndexItem, filter},
    layout::{Dims, Layout, MAX_DIMS, broadcast_shapes},
    reduce::{Reduce, dot, max, mean, min, reduce_axis, sum},
    storage::Storage,
};
