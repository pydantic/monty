//! Check generator and task ownership while the interpreter heap is still live.
#![cfg(feature = "ref-count-return")]

mod anyio;
mod asyncio;
mod baseline;
mod composition;
mod generators;
mod iterator_loop;
mod native_cancellation;
mod structured_cleanup;
mod support;
