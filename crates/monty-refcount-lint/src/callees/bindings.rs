use crate::{
    syntax::{fields, split_top_level},
    types::{generic, same_spelling, type_tokens},
};

/// One-way matching of a MIR signature. Bindings belong to one candidate at one call site.
/// Discard the whole candidate on a mismatch; a failed match can leave partial bindings.
pub(crate) struct Bindings<'a> {
    vars: &'a [String],
    bound: Vec<(&'a str, &'a str)>,
}

impl<'a> Bindings<'a> {
    pub(crate) fn new(vars: &'a [String]) -> Self {
        Self {
            vars,
            bound: Vec::new(),
        }
    }

    pub(crate) fn with_self(vars: &'a [String], target: &'a str) -> Self {
        Self {
            vars,
            bound: vec![("Self", target)],
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&'a str> {
        self.bound
            .iter()
            .find_map(|&(param, value)| (param == name).then_some(value))
    }

    pub(crate) fn matches(&mut self, formal: &'a str, actual: &'a str) -> bool {
        if self.vars.is_empty() && self.bound.is_empty() && same_spelling(formal, actual) {
            return true;
        }
        if formal.starts_with('\'') && formal != "'static" && actual == "'_" {
            return true;
        }
        if let Some((_, bound)) = self.bound.iter_mut().find(|(param, _)| *param == formal) {
            if *bound == actual {
                return true;
            }
            if !same_spelling(bound, actual) {
                return false;
            }
            // Keep the more qualified witness. A short spelling between `a::Item` and
            // `b::Item` must not make the two paths compatible.
            if type_tokens(bound).zip(type_tokens(actual)).all(|(a, b)| b.ends_with(a)) {
                *bound = actual;
                return true;
            }
            return type_tokens(bound).zip(type_tokens(actual)).all(|(a, b)| a.ends_with(b));
        }
        if self.vars.iter().any(|var| var == formal) {
            if actual.is_empty() {
                return false;
            }
            self.bound.push((formal, actual));
            return true;
        }
        if let Some(result) = formal.strip_prefix("fn() -> ") {
            return actual
                .strip_prefix("fn() -> ")
                .is_some_and(|ty| self.matches(result, ty));
        }
        if let Some(formal) = formal.strip_prefix('&') {
            let Some(actual) = actual.strip_prefix('&') else {
                return false;
            };
            return match (formal.strip_prefix("mut "), actual.strip_prefix("mut ")) {
                (Some(f), Some(a)) => self.matches(f, a),
                (None, None) => self.matches(formal, actual),
                _ => false,
            };
        }
        if let Some((path, args)) = generic(formal)
            && !path.is_empty()
            && !path.contains(' ')
        {
            return generic(actual)
                .is_some_and(|(other, params)| same_spelling(path, other) && self.list(args, params, ","));
        }
        for (open, close) in [('(', ')'), ('[', ']')] {
            if let Some(formal) = formal.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
                return actual
                    .strip_prefix(open)
                    .and_then(|s| s.strip_suffix(close))
                    .is_some_and(|actual| {
                        self.list(
                            formal,
                            actual,
                            if open == '[' && split_top_level(formal, ";").is_some() {
                                ";"
                            } else {
                                ","
                            },
                        )
                    });
            }
        }
        same_spelling(formal, actual) || (formal.starts_with("impl ") && !actual.is_empty())
    }

    pub(crate) fn list(&mut self, formal: &'a str, actual: &'a str, separator: &'static str) -> bool {
        let mut actual = fields(actual, separator);
        fields(formal, separator).all(|formal| actual.next().is_some_and(|actual| self.matches(formal, actual)))
            && actual.next().is_none()
    }
}
