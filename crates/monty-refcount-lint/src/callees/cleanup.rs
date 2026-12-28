//! Check unary contextual destructors with the payload type supplied by a trait call.

use syn::{GenericArgument, ItemImpl, Path, PathArguments, Type, TypeParamBound};

use super::{Callees, Signature, trait_parts};
use crate::{
    BodyView, Call, Mir,
    instances::Instance,
    types::{Locals, Owners, basename, generic, mutable_borrow, place_type, same_spelling},
};

/// `impl<C, U: DropWithContext<C>> DropWithContext<C> for Carrier<U>`. Extra bounds,
/// projections and specialized receivers need more witnesses than the payload alone.
fn unary_bound(header: &str, head: &str, param: &str, ctx: &str) -> bool {
    fn argument(path: &Path, name: &str, arg: &str) -> bool {
        let Some(segment) = path.segments.last() else {
            return false;
        };
        let PathArguments::AngleBracketed(args) = &segment.arguments else {
            return false;
        };
        segment.ident == name
            && args.args.len() == 1
            && matches!(args.args.first(),
            Some(GenericArgument::Type(Type::Path(p))) if p.qself.is_none() && p.path.is_ident(arg))
    }

    let Ok(item) = syn::parse_str::<ItemImpl>(&format!("{header} {{}}")) else {
        return false;
    };
    let cleanup = |p: &Path| p.segments.len() == 1 && argument(p, "DropWithContext", ctx);
    matches!(item.self_ty.as_ref(), Type::Path(p) if p.qself.is_none() && argument(&p.path, basename(head), param))
        && item.trait_.as_ref().is_some_and(|(p, _)| cleanup(p))
        && item.generics.where_clause.is_none()
        && item.generics.params.len() == 2
        && item
            .generics
            .type_params()
            .any(|p| p.ident == ctx && p.bounds.is_empty())
        && item.generics.type_params().any(|p| {
            p.ident == param
                && p.bounds.len() == 1
                && matches!(p.bounds.first(), Some(TypeParamBound::Trait(b)) if b.maybe.is_none() && b.lifetimes.is_none() && cleanup(&b.path))
        })
}

impl<'a> Callees<'a> {
    pub(super) fn index_unary_cleanup(&mut self, view: BodyView<'_, 'a>, sig: &Signature<'a>, header: &str) {
        if let [receiver, context] = sig.parameters.as_slice()
            && let Some((head, param)) = generic(receiver)
            && let Some(("DropWithContext", ctx)) = generic(&sig.trait_name)
            && mutable_borrow(context) == Some(ctx)
            && sig.result == "()"
            && unary_bound(header, head, param, ctx)
        {
            self.unary_cleanup
                .entry(head)
                .and_modify(|old| *old = None)
                .or_insert_with(|| Instance::supports(view, param).then_some((sig.name, param)));
        }
    }

    pub(crate) fn cleanup_instance(
        &self,
        mir: &Mir<'_>,
        call: &Call<'_>,
        locals: &Locals<'_>,
        owners: &Owners,
    ) -> Option<Instance> {
        let (receiver, tr) = trait_parts(call.callee.strip_suffix("::drop_with")?)?;
        let (head, arg) = generic(receiver)?;
        let &(body, parameter) = self.unary_cleanup.get(head)?.as_ref()?;
        let ("DropWithContext", ctx) = generic(tr)? else {
            return None;
        };
        let [value, context] = mir.arguments(call) else {
            return None;
        };
        let ty = place_type(value.text, locals);
        let (value_head, witness) = generic(&ty)?;
        if value_head != head
            || !same_spelling(arg, witness)
            || !owners.may_own(witness, false)
            || !mutable_borrow(&place_type(context.text, locals)).is_some_and(|ty| same_spelling(ty, ctx))
        {
            return None;
        }
        Some(Instance {
            body: body.into(),
            parameter: parameter.into(),
            witness: witness.into(),
        })
    }
}
