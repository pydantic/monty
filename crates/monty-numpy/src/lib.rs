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
mod shape;
mod sort;
mod stats;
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
    index::{IndexItem, filter, nonzero, put, put_points, take, take_points},
    layout::{Dims, Layout, MAX_DIMS, broadcast_shapes},
    reduce::{
        Reduce, all, any, arg_extremum, cumulative, dot, equal, max, mean, median, merge_axes, min, prod, reduce,
        reduce_axis, sum, variance,
    },
    shape::{cross, delete, diag, diff, fill_diagonal, meshgrid, outer, pad, repeat, roll, take_along, tile, triangle},
    sort::{argsort, sort, unique},
    stats::{
        ConvolveMode, Norm, Uniques, argwhere, bincount, convolve, corrcoef, count_nonzero, cov, digitize, histogram,
        histogram_edges, interp, isin, lexsort, nan_reduce, nan_to_num, norm, quantiles, searchsorted, trace,
        unique_parts, weighted_average,
    },
    storage::Storage,
};
