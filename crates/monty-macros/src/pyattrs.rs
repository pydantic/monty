use std::{collections::HashSet, mem};

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{Attribute, GenericArgument, ImplItem, ItemImpl, PathArguments, Type, punctuated::Punctuated};

pub(crate) fn expand(args: TokenStream, mut input: ItemImpl) -> syn::Result<TokenStream> {
    if input.trait_.is_none() {
        return Err(syn::Error::new_spanned(
            &input,
            "#[pyattrs] requires a trait implementation",
        ));
    }
    let receiver = input.items.iter().find_map(|item| match item {
        ImplItem::Type(item) if item.ident == "Receiver" => Some(&item.ty),
        _ => None,
    });
    let receiver = receiver.ok_or_else(|| syn::Error::new_spanned(&input, "declare type Receiver"))?;
    let projection = match receiver {
        Type::Tuple(tuple) if tuple.elems.is_empty() => None,
        _ => Some(project_receiver(receiver)?),
    };
    let instance_receiver = |name: &syn::Ident| {
        projection
            .as_ref()
            .ok_or_else(|| syn::Error::new_spanned(name, "instance methods require a native receiver type"))
    };
    // Both impls are generated, even though their bodies retain the source's spans.
    input.impl_token = syn::Token![impl](Span::call_site());
    let mut table_impl = input.clone();
    table_impl.items.retain(|item| matches!(item, ImplItem::Type(_)));
    input.trait_ = None;
    if let Type::Path(owner) = &*input.self_ty
        && owner.path.segments.iter().all(|segment| segment.arguments.is_empty())
    {
        input.generics = syn::Generics::default();
    }
    let owner = inferred_lifetimes((*input.self_ty).clone());
    let mut names = HashSet::new();
    let mut entries = Vec::new();
    let mut arms = Vec::new();
    let mut indices = Vec::new();

    let mut register = |name: &syn::Ident, definition: TokenStream, cfg: TokenStream| -> syn::Result<()> {
        if !names.insert(name.to_string()) {
            return Err(syn::Error::new_spanned(name, "duplicate Python attribute name"));
        }
        let key = quote!(crate::intern::StaticStrings::#name);
        indices.push(quote!(#cfg #name));
        entries.push(quote!(#cfg (#key, #definition)));
        arms.push(quote!(#cfg #key => Some(Self::TABLE.entries[AttrIndex::#name as usize].1)));
        Ok(())
    };
    let method_entry = |name: &syn::Ident, call: TokenStream, projection: &TokenStream| {
        quote! {
            crate::py_attrs::AttrDef::Method(|this, args, vm| {
                let Some(receiver) = (#projection) else {
                    return crate::py_attrs::invalid_receiver(crate::intern::StaticStrings::#name, args, vm);
                };
                (#call).map(Into::into)
            })
        }
    };
    if !args.is_empty() {
        let options: syn::MetaList = syn::parse2(args)?;
        if !options.path.is_ident("pytrait_adapters") {
            return Err(syn::Error::new_spanned(options.path, "expected pytrait_adapters(...)"));
        }
        for adapter in options.parse_args_with(Punctuated::<syn::Ident, syn::Token![,]>::parse_terminated)? {
            let (name, call) = trait_adapter(&adapter)?;
            let projection = instance_receiver(&adapter)?;
            // Tuple subclasses and directory walks use a different payload from the table's receiver.
            let receiver = if name == "DunderIter" || name == "DunderNext" {
                quote!(Some(this))
            } else {
                projection.clone()
            };
            register(&name, method_entry(&name, call, &receiver), TokenStream::new())?;
        }
    }

    for item in &mut input.items {
        match item {
            ImplItem::Type(item) if item.ident == "Receiver" => {}
            ImplItem::Fn(method) => {
                let mut annotation = None;
                let mut remaining = Vec::new();
                for attr in mem::take(&mut method.attrs) {
                    if let Some(kind) = Kind::from_attr(&attr) {
                        if annotation.is_some() {
                            return Err(syn::Error::new_spanned(
                                attr,
                                "use one Python attribute annotation per function",
                            ));
                        }
                        annotation = Some(kind.parse_registration(&attr)?);
                    } else {
                        remaining.push(attr);
                    }
                }
                method.attrs = remaining;
                let Some(Registration { kind, name }) = annotation else {
                    continue;
                };
                if method.attrs.iter().any(|attr| attr.path().is_ident("cfg_attr")) {
                    return Err(syn::Error::new_spanned(
                        method,
                        "use #[cfg] for conditional Python attributes",
                    ));
                }
                let handler = &method.sig.ident;
                let key = quote!(crate::intern::StaticStrings::#name);
                let cfg = method.attrs.iter().filter(|attr| attr.path().is_ident("cfg"));
                let cfg = quote!(#(#cfg)*);
                let definition = match kind {
                    Kind::Getter(options) => {
                        let projection = instance_receiver(handler)?;
                        let descriptor = options
                            .descriptor_kind
                            .unwrap_or_else(|| quote!(Some(crate::py_attrs::DescriptorKind::GetSet)));
                        let set = if let Some(setter) = options.setter {
                            quote!(Some(|this, value, vm| {
                                let Some(receiver) = (#projection) else {
                                    crate::heap::DropWithContext::drop_with(value, vm);
                                    return Err(crate::py_attrs::invalid_receiver_error(#key));
                                };
                                crate::py_attrs::IntoAttrResult::into_attr_result(<#owner>::#setter(receiver, value, vm))
                            }))
                        } else {
                            quote!(None)
                        };
                        quote!(crate::py_attrs::AttrDef::Accessor(crate::py_attrs::Accessor {
                            descriptor: #descriptor,
                            get: |this, vm| {
                                let Some(receiver) = (#projection) else {
                                    return Err(crate::py_attrs::invalid_receiver_error(#key));
                                };
                                crate::py_attrs::IntoAttrResult::into_attr_result(<#owner>::#handler(receiver, vm))
                            },
                            set: #set,
                        }))
                    }
                    Kind::Method => method_entry(
                        &name,
                        quote!(<#owner>::#handler(receiver, args, vm)),
                        instance_receiver(handler)?,
                    ),
                    Kind::ClassMethod => quote! {
                        crate::py_attrs::AttrDef::ClassMethod(|this, args, vm| <#owner>::#handler(#key, this, args, vm))
                    },
                    Kind::StaticMethod => quote! {
                        crate::py_attrs::AttrDef::StaticMethod(|args, vm| <#owner>::#handler(args, vm).map(Into::into))
                    },
                    Kind::Value => quote!(crate::py_attrs::AttrDef::Value(<#owner>::#handler)),
                };
                register(&name, definition, cfg)?;
            }
            _ => {
                return Err(syn::Error::new_spanned(
                    item,
                    "#[pyattrs] supports Receiver and associated functions only",
                ));
            }
        }
    }
    input.items.retain(|item| matches!(item, ImplItem::Fn(_)));
    // Cfg-gated enum variants keep lookup indices aligned with the filtered entries.
    table_impl.items.push(syn::parse_quote! {
        const TABLE: crate::py_attrs::AttrTable = {
            enum AttrIndex {
                #(#indices,)*
            }
            crate::py_attrs::AttrTable {
                entries: &[#(#entries,)*],
                lookup: |name| match name {
                    #(#arms,)*
                    _ => None,
                },
            }
        };
    });
    Ok(quote!(#input #table_impl))
}

/// Binds positional operands before calling the native receiver. Only assignment takes ownership of them.
fn trait_adapter(adapter: &syn::Ident) -> syn::Result<(syn::Ident, TokenStream)> {
    let ops = quote!(crate::py_attrs::pytrait_adapters);
    let py_trait = quote!(crate::types::PyTrait);
    let (key, arity, call): (_, usize, _) = match adapter.to_string().as_str() {
        "__len__" => ("DunderLen", 0, quote!(#ops::length(receiver, vm))),
        "__iter__" => ("DunderIter", 0, quote!(#py_trait::py_iter(receiver, vm))),
        "__next__" => ("DunderNext", 0, quote!(#ops::next(receiver, vm))),
        "__repr__" => ("DunderRepr", 0, quote!(#ops::repr(this, vm))),
        "__str__" => ("DunderStr", 0, quote!(#py_trait::py_str(receiver, vm))),
        "__hash__" => ("DunderHash", 0, quote!(#ops::hash(receiver, vm))),
        "__getitem__" => ("DunderGetitem", 1, quote!(#py_trait::py_getitem(receiver, other, vm))),
        "__contains__" => ("DunderContains", 1, quote!(#ops::contains(receiver, other, vm))),
        "__eq__" => ("DunderEq", 1, quote!(#ops::equal(receiver, other, vm))),
        "__lt__" => (
            "DunderLt",
            1,
            quote!(#ops::order(receiver, other, crate::expressions::CmpOperator::Lt, vm)),
        ),
        "__le__" => (
            "DunderLe",
            1,
            quote!(#ops::order(receiver, other, crate::expressions::CmpOperator::LtE, vm)),
        ),
        "__gt__" => (
            "DunderGt",
            1,
            quote!(#ops::order(receiver, other, crate::expressions::CmpOperator::Gt, vm)),
        ),
        "__ge__" => (
            "DunderGe",
            1,
            quote!(#ops::order(receiver, other, crate::expressions::CmpOperator::GtE, vm)),
        ),
        "__add__" => ("DunderAdd", 1, quote!(#ops::add(receiver, other, vm))),
        "__mul__" => (
            "DunderMul",
            1,
            quote!(#ops::repeat(#py_trait::py_mul_impl(receiver, other, vm)?, other, vm)),
        ),
        "__rmul__" => (
            "DunderRmul",
            1,
            quote!(#ops::repeat(#py_trait::py_rmul_impl(receiver, other, vm)?, other, vm)),
        ),
        "__mod__" => (
            "DunderMod",
            1,
            quote!(
                #py_trait::py_mod_impl(receiver, other, vm)
                    .map(|result| result.unwrap_or(crate::value::Value::NotImplemented))
            ),
        ),
        "__iadd__" => ("DunderIadd", 1, quote!(#ops::inplace_add(receiver, other, vm))),
        "__imul__" => ("DunderImul", 1, quote!(#ops::inplace_repeat(receiver, other, vm))),
        "__setitem__" => (
            "DunderSetitem",
            2,
            quote!(#py_trait::py_setitem(receiver, key, value, vm).map(|()| crate::value::Value::None)),
        ),
        _ => return Err(syn::Error::new_spanned(adapter, "unknown PyTrait adapter")),
    };
    let (pattern, guard) = match arity {
        0 => (quote!(Empty), quote!()),
        1 => (quote!(One(other)), quote!(crate::defer_drop!(other, vm);)),
        2 => (quote!(Two(key, value)), quote!()),
        _ => unreachable!(),
    };
    let key = syn::Ident::new(key, adapter.span());
    let call = quote! {{
        let crate::args::ArgValues::#pattern = args else {
            return Err(#ops::wrong_args(receiver, stringify!(#adapter), #arity, args, vm));
        };
        #guard
        #call
    }};
    Ok((key, call))
}

/// One entry in the generated Python attribute table.
struct Registration {
    kind: Kind,
    name: syn::Ident,
}

/// The annotation that determines how to call the registered function.
enum Kind {
    Method,
    ClassMethod,
    StaticMethod,
    Getter(GetterOptions),
    Value,
}

/// `#[pyget]` defaults to a read-only getset descriptor.
#[derive(Default)]
struct GetterOptions {
    /// An omitted option defaults to getset. Explicit `instance_only` emits `None` in the table.
    descriptor_kind: Option<TokenStream>,
    setter: Option<syn::Ident>,
}

impl Kind {
    /// All annotations start with a static key. Only getters take additional options.
    fn parse_registration(mut self, attr: &Attribute) -> syn::Result<Registration> {
        let mut name = None;
        attr.parse_nested_meta(|arg| {
            if name.is_none() {
                name = Some(arg.path.require_ident()?.clone());
                return Ok(());
            }
            let Self::Getter(options) = &mut self else {
                return Err(arg.error("expected one StaticStrings key"));
            };
            if arg.path.is_ident("member") && options.descriptor_kind.is_none() {
                options.descriptor_kind = Some(quote!(Some(crate::py_attrs::DescriptorKind::Member)));
            } else if arg.path.is_ident("instance_only") && options.descriptor_kind.is_none() {
                options.descriptor_kind = Some(quote!(None));
            } else if arg.path.is_ident("set") && options.setter.is_none() {
                options.setter = Some(arg.value()?.parse()?);
            } else {
                return Err(arg.error("invalid or duplicate #[pyget] option"));
            }
            Ok(())
        })?;
        let name = name.ok_or_else(|| syn::Error::new_spanned(attr, "expected a StaticStrings key"))?;
        Ok(Registration { kind: self, name })
    }

    fn from_attr(attr: &Attribute) -> Option<Self> {
        if attr.path().is_ident("pymethod") {
            Some(Self::Method)
        } else if attr.path().is_ident("pyclassmethod") {
            Some(Self::ClassMethod)
        } else if attr.path().is_ident("pystaticmethod") {
            Some(Self::StaticMethod)
        } else if attr.path().is_ident("pyget") {
            Some(Self::Getter(GetterOptions::default()))
        } else if attr.path().is_ident("pyvalue") {
            Some(Self::Value)
        } else {
            None
        }
    }
}

/// Projects a native view; rustc checks the receiver's generic arguments and handler signature.
fn project_receiver(ty: &Type) -> syn::Result<TokenStream> {
    let Type::Path(path) = ty else {
        return Err(syn::Error::new_spanned(ty, "expected a named receiver type"));
    };
    let segment = path.path.segments.last().expect("type paths are nonempty");
    let (variant, value) = match segment.ident.to_string().as_str() {
        "PyValue" => return Ok(quote!(Some(this))),
        "PyStr" => (quote!(Str), quote!(value)),
        "PyBytes" => (quote!(Bytes), quote!(value)),
        "PyInt" => (quote!(Int), quote!(value)),
        "f64" => (quote!(Float), quote!(*value)),
        "NativeMethod" => (quote!(NativeMethod), quote!(*value)),
        "bool" => (quote!(Bool), quote!(*value)),
        "HeapRead" | "HeapReadMut" | "HeapObjectRead" => {
            let PathArguments::AngleBracketed(args) = &segment.arguments else {
                return Err(syn::Error::new_spanned(ty, "expected a heap payload type"));
            };
            let native = args
                .args
                .iter()
                .find_map(|arg| match arg {
                    GenericArgument::Type(ty) => Some(ty),
                    _ => None,
                })
                .ok_or_else(|| syn::Error::new_spanned(ty, "expected a heap payload type"))?;
            return Ok(quote!(<#native as crate::py_value::PyValuePayload>::from_py_value(this)));
        }
        _ => return Err(syn::Error::new_spanned(ty, "unsupported native receiver type")),
    };
    Ok(quote! {
        match this {
            crate::py_value::PyValue::#variant(value) => Some(#value),
            _ => None,
        }
    })
}

/// Adapters must accept every VM lifetime, independently of the namespace impl's lifetime.
fn inferred_lifetimes(mut owner: Type) -> Type {
    if let Type::Path(path) = &mut owner {
        for segment in &mut path.path.segments {
            if let PathArguments::AngleBracketed(args) = &mut segment.arguments {
                for arg in &mut args.args {
                    if let GenericArgument::Lifetime(lifetime) = arg {
                        *lifetime = syn::Lifetime::new("'_", lifetime.apostrophe);
                    }
                }
            }
        }
    }
    owner
}

#[cfg(test)]
mod tests {
    use super::expand;

    #[test]
    fn rejects_invalid_attribute_declarations() {
        for (members, expected) in [
            ("", "declare type Receiver"),
            (
                "type Receiver = bool; #[pyget(A, set = a, set = b)] fn get() {}",
                "invalid or duplicate #[pyget] option",
            ),
            (
                "type Receiver = bool; #[pyget(A)] fn a() {} #[pyget(A)] fn b() {}",
                "duplicate Python attribute name",
            ),
            (
                "type Receiver = bool; #[pyget(A, member, instance_only)] fn a() {}",
                "invalid or duplicate #[pyget] option",
            ),
            (
                "type Receiver = bool; #[pyget(A, unknown)] fn a() {}",
                "invalid or duplicate #[pyget] option",
            ),
            ("type Receiver = &bool;", "expected a named receiver type"),
            (
                "type Receiver = (); #[pymethod(A)] fn first() {}",
                "instance methods require a native receiver type",
            ),
            ("type Receiver = i32;", "unsupported native receiver type"),
            ("type Receiver = HeapRead;", "expected a heap payload type"),
            ("type Receiver = HeapRead<'h>;", "expected a heap payload type"),
            (
                "type Receiver = bool; const KEY: u8 = 0;",
                "#[pyattrs] supports Receiver and associated functions only",
            ),
            (
                "type Receiver = bool; #[pymethod()] fn first() {}",
                "expected a StaticStrings key",
            ),
            (
                "type Receiver = bool; #[pymethod(A, B)] fn first() {}",
                "expected one StaticStrings key",
            ),
            (
                "type Receiver = bool; #[pymethod(A)] #[pyvalue(B)] fn first() {}",
                "use one Python attribute annotation per function",
            ),
            (
                "type Receiver = bool; #[pymethod(A)] #[cfg_attr(test, cfg(any()))] fn first() {}",
                "use #[cfg] for conditional Python attributes",
            ),
            (
                "type Receiver = bool; #[pymethod(A)] fn first() {} #[pyvalue(A)] fn second() {}",
                "duplicate Python attribute name",
            ),
        ] {
            let input = syn::parse_str(&format!("impl PyAttrs for Methods {{ {members} }}")).unwrap();
            assert_eq!(
                expand(quote::quote!(), input).unwrap_err().to_string(),
                expected,
                "{members}"
            );
        }

        let inherent = syn::parse_quote!(impl Methods {});
        assert_eq!(
            expand(quote::quote!(), inherent).unwrap_err().to_string(),
            "#[pyattrs] requires a trait implementation"
        );
    }

    #[test]
    fn rejects_invalid_pytrait_adapters() {
        for (options, members, expected) in [
            ("other(__iter__)", "", "expected pytrait_adapters(...)"),
            ("pytrait_adapters(__missing__)", "", "unknown PyTrait adapter"),
            (
                "pytrait_adapters(__iter__, __iter__)",
                "",
                "duplicate Python attribute name",
            ),
            (
                "pytrait_adapters(__next__)",
                "#[pymethod(DunderNext)] fn next() {}",
                "duplicate Python attribute name",
            ),
            (
                "pytrait_adapters(__eq__)",
                "#[pymethod(DunderEq)] fn equal() {}",
                "duplicate Python attribute name",
            ),
        ] {
            let input = syn::parse_str(&format!(
                "impl PyAttrs for Methods {{ type Receiver = PyInt<'h>; {members} }}"
            ))
            .unwrap();
            let error = expand(options.parse().unwrap(), input).unwrap_err();
            assert_eq!(error.to_string(), expected, "{options}");
        }
    }
}
