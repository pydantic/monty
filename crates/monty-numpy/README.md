# monty-numpy

The array engine behind Monty's `numpy` module: dtypes, element storage, layouts and kernels.

This crate knows nothing about the interpreter.
It takes and returns its own types, reports [`NdError`], and asks the caller's [`Budget`] before every element allocation.
The `monty` crate holds the Python-facing module and maps errors to Python exceptions.

Element buffers are [`arrow-buffer`](https://docs.rs/arrow-buffer) buffers.
The kernels are plain loops over typed slices: none of arrow's compute kernels are linked.
