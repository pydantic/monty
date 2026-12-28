//! Concrete views of generic bodies checked on behalf of callers passing owners.

use std::{collections::HashMap, sync::LazyLock};

use regex::Regex;

use crate::{
    Body, BodyView, Mir, StatementKind,
    syntax::fields,
    types::{Locals, Owners, Ownership, mutable_borrow, regex, result_args, signature, type_tokens},
};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Instance {
    pub body: String,
    pub parameter: String,
    pub witness: String,
}

// A binder is a whole, unqualified identifier, never a path component or quoted constant.
static TOKEN: LazyLock<Regex> = LazyLock::new(|| regex(r#""(?:\\.|[^"\\])*"|(?:r#)?\w+(?:::(?:r#)?\w+)*"#));

impl Instance {
    pub(super) fn self_loan(view: BodyView<'_, '_>) -> bool {
        let Some((args, _)) = signature(view.body) else {
            return false;
        };
        fields(args, ",")
            .filter_map(|arg| mutable_borrow(arg.split_once(": ")?.1))
            .any(|ty| type_tokens(ty).any(|t| t == "Self"))
            && Self::supports(view, "Self")
    }

    /// One type binder only. Associated types and opaque parameters need more witnesses.
    pub(super) fn supports(view: BodyView<'_, '_>, parameter: &str) -> bool {
        let projection = format!("{parameter}::");
        let supported = |ty: &str| {
            !["impl ", " as ", &projection, "{closure@"]
                .iter()
                .any(|p| ty.contains(p))
        };
        signature(view.body).is_some_and(|(args, ret)| supported(args) && supported(ret))
            && view.mir.locals[view.body.locals.clone()]
                .iter()
                .all(|l| supported(l.ty))
            && view.statements().all(|row| !matches!(row.kind, StatementKind::Other))
    }

    /// Rustc can drop the entire Result on the edge for its untouched arm. Specializing
    /// the opposite arm adds no obligation if this payload is unchanged and not tracked.
    pub(super) fn unchanged_result_arm(
        body: &Body<'_>,
        place: &str,
        tag: &str,
        template: &Locals<'_>,
        locals: &Locals<'_>,
        owners: &Owners,
    ) -> bool {
        let Some(&ty) = locals.get(place) else { return false };
        let standard = ty.starts_with("std::result::Result<")
            || signature(body).is_some_and(|(_, ret)| {
                ret == ty && locals.get("_0").is_some_and(|r| r.starts_with("std::result::Result<"))
            });
        let arm = |(ok, err)| match tag {
            "0" => Some(ok),
            "1" => Some(err),
            _ => None,
        };
        standard
            && result_args(ty).and_then(arm).is_some_and(|t| {
                owners.classify(t, true) == Ownership::Plain
                    && template.get(place).and_then(|s| result_args(s)).and_then(arm) == Some(t)
            })
    }

    pub(super) fn check(&self, view: BodyView<'_, '_>, check: impl FnOnce(&Mir<'_>)) {
        let substitute = |text: &str| {
            let mut out = String::new();
            let mut last = 0;
            for m in TOKEN.find_iter(text).filter(|m| m.as_str() == self.parameter) {
                let before = &text[..m.start()];
                let after = &text[m.end()..];
                if before.ends_with(['\'', '.'])
                    || before.ends_with("::")
                    || before.ends_with("const ")
                    || after.starts_with([':', '('])
                    || (before.ends_with(" as ") && after.starts_with(')'))
                {
                    continue;
                }
                out.push_str(&text[last..m.start()]);
                out.push_str(&self.witness);
                last = m.end();
            }
            out.push_str(&text[last..]);
            out
        };
        let (name, signature) = view.body.header.split_at(3 + self.body.len());
        let header = format!("{name}{}", substitute(signature));
        let local_types: Vec<_> = view.mir.locals[view.body.locals.clone()]
            .iter()
            .map(|local| substitute(local.ty))
            .collect();
        let edits: HashMap<_, _> = view
            .statements()
            .filter(|s| s.text.contains(&self.parameter))
            .map(|row| (row.line, substitute(row.text)))
            .collect();
        let mut mir = view.project(&edits, &[]);
        mir.bodies[0].header = &header;
        for (local, ty) in mir.locals.iter_mut().zip(&local_types) {
            local.ty = ty;
        }
        check(&mir);
    }
}
