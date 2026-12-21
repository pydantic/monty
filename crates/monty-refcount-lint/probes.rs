//! Compiled separately with MIR inlining. Generic arguments keep the callback and both variants visible.

pub fn probe_map<T, U, E, F: FnOnce(T) -> U>(input: Result<T, E>, mapper: F) -> Result<U, E> {
    input.map(mapper)
}

pub fn probe_map_err<T, E, U, F: FnOnce(E) -> U>(input: Result<T, E>, mapper: F) -> Result<T, U> {
    input.map_err(mapper)
}

pub fn probe_and_then<T, E, U, F: FnOnce(T) -> Result<U, E>>(input: Result<T, E>, mapper: F) -> Result<U, E> {
    input.and_then(mapper)
}

pub fn probe_or_else<T, E, U, F: FnOnce(E) -> Result<T, U>>(input: Result<T, E>, mapper: F) -> Result<T, U> {
    input.or_else(mapper)
}

pub fn probe_option_map<T, U, F: FnOnce(T) -> U>(input: Option<T>, mapper: F) -> Option<U> {
    input.map(mapper)
}

pub fn probe_option_and_then<T, U, F: FnOnce(T) -> Option<U>>(input: Option<T>, mapper: F) -> Option<U> {
    input.and_then(mapper)
}
