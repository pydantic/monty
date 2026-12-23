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
pub mod random;
mod reduce;
mod sort;
mod storage;

pub use crate::{
    array::{Array, ArrayBuilder, ArrayView},
    assign::{assign, assign_where},
    create::{arange, concatenate, eye, filled, linspace},
    dtype::{DType, Scalar},
    elementwise::{
        BinaryOp, CompareOp, Operand, UnaryOp, binary, binary_in_place, compare, isclose, round, select, unary,
    },
    error::{Budget, NdError, NdResult},
    fmt::{FormatStyle, format_array},
    index::{IndexItem, filter, nonzero, put, take},
    layout::{Dims, Layout, MAX_DIMS, broadcast_shapes},
    reduce::{
        Reduce, all, any, arg_extremum, cumsum, dot, equal, max, mean, median, min, prod, reduce_axis, sum, variance,
    },
    sort::{argsort, sort, unique},
    storage::Storage,
};
