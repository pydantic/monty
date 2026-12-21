//! Compile each Rust fixture with the refcount lint's pinned rustc and check its findings.
//! Snapshot source locations and ownership operations, not MIR temporaries or block numbers.

#[path = "suite/adapters.rs"]
mod adapters;
mod common;
#[path = "suite/findings.rs"]
mod findings;
#[path = "suite/parser.rs"]
mod parser;
#[path = "suite/policy.rs"]
mod policy;
