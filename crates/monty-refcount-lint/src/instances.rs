//! Concrete views of local trait defaults checked on behalf of a caller lending an owner.

use std::{collections::HashMap, sync::LazyLock};

use regex::{Captures, Regex};

use crate::{
    BodyView, Mir, StatementKind,
    syntax::fields,
    types::{mutable_borrow, regex, signature, type_tokens},
};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Instance {
    pub body: String,
    pub witness: String,
}

// Quoted MIR constants are data, even when a string contains the name `Self`.
static SELF: LazyLock<Regex> = LazyLock::new(|| regex(r#"\"(?:\\.|[^\"\\])*\"|\bSelf\b"#));

impl Instance {
    /// Only `Self` is instantiated. Opaque parameters and associated types need additional witnesses.
    pub(super) fn supports(view: BodyView<'_, '_>) -> bool {
        let Some((args, _)) = signature(view.body) else {
            return false;
        };
        let supported = |ty: &str| !["impl ", " as ", "Self::", "{closure@"].iter().any(|p| ty.contains(p));
        fields(args, ",")
            .filter_map(|arg| mutable_borrow(arg.split_once(": ")?.1))
            .any(|ty| type_tokens(ty).any(|t| t == "Self"))
            && supported(view.body.header)
            && view.mir.locals[view.body.locals.clone()]
                .iter()
                .all(|l| supported(l.ty))
            && view.statements().all(|row| !matches!(row.kind, StatementKind::Other))
    }

    pub(super) fn check(&self, view: BodyView<'_, '_>, check: impl FnOnce(&Mir<'_>)) {
        let substitute = |text: &str, ty: &str| {
            SELF.replace_all(text, |m: &Captures<'_>| {
                if &m[0] == "Self" {
                    ty.to_owned()
                } else {
                    m[0].to_owned()
                }
            })
            .into_owned()
        };
        let header = substitute(view.body.header, &self.witness);
        let local_types: Vec<_> = view.mir.locals[view.body.locals.clone()]
            .iter()
            .map(|local| substitute(local.ty, &self.witness))
            .collect();
        let edits: HashMap<_, _> = view
            .statements()
            .filter(|s| s.text.contains("Self"))
            .map(|row| (row.line, substitute(row.text, &self.witness)))
            .collect();
        let mut mir = view.project(&edits, &[]);
        mir.bodies[0].header = &header;
        for (local, ty) in mir.locals.iter_mut().zip(&local_types) {
            local.ty = ty;
        }
        check(&mir);
    }
}
