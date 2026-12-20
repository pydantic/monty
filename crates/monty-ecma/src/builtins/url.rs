//! `URL` and `URLSearchParams` (the WHATWG URL Standard, through the `url`
//! crate's `quirks` API, which implements the standard's getters and setters),
//! and the URI functions `encodeURIComponent`, `encodeURI`, `decodeURIComponent`
//! and `decodeURI`.
//!
//! A `URL` owns its `searchParams` object and the params own their `URL`, so
//! each side can update the other; the collector reclaims the cycle.

use std::{array, str};

use url::{Url, form_urlencoded, quirks};

use crate::{
    builtins::{
        NativeFn, arg, install_constructor, install_function, install_getter, install_tag, raw_object, require_callable,
    },
    error::{RunResult, Throw},
    heap::{FunctionObject, HeapId, IterKind, ObjectClass, PropFlags, PropertyKey, SearchParamsData, UrlData},
    intern::WellKnownSymbol,
    realm::ErrorKind,
    string::JsString,
    value::JsValue,
    vm::Vm,
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let object_prototype = vm.session.realm.object_prototype;
    let url_prototype = raw_object(vm, Some(object_prototype));
    vm.session.realm.url_prototype = url_prototype;
    for (name, getter, setter) in [
        ("href", NativeFn::UrlProtoHref, Some(NativeFn::UrlProtoSetHref)),
        ("origin", NativeFn::UrlProtoOrigin, None),
        (
            "protocol",
            NativeFn::UrlProtoProtocol,
            Some(NativeFn::UrlProtoSetProtocol),
        ),
        (
            "username",
            NativeFn::UrlProtoUsername,
            Some(NativeFn::UrlProtoSetUsername),
        ),
        (
            "password",
            NativeFn::UrlProtoPassword,
            Some(NativeFn::UrlProtoSetPassword),
        ),
        ("host", NativeFn::UrlProtoHost, Some(NativeFn::UrlProtoSetHost)),
        (
            "hostname",
            NativeFn::UrlProtoHostname,
            Some(NativeFn::UrlProtoSetHostname),
        ),
        ("port", NativeFn::UrlProtoPort, Some(NativeFn::UrlProtoSetPort)),
        (
            "pathname",
            NativeFn::UrlProtoPathname,
            Some(NativeFn::UrlProtoSetPathname),
        ),
        ("search", NativeFn::UrlProtoSearch, Some(NativeFn::UrlProtoSetSearch)),
        ("searchParams", NativeFn::UrlProtoSearchParams, None),
        ("hash", NativeFn::UrlProtoHash, Some(NativeFn::UrlProtoSetHash)),
    ] {
        install_getter(vm, url_prototype, name, getter);
        if let Some(setter) = setter {
            let atom = vm.session.interns.intern_str(name);
            let function = vm.new_function_object(FunctionObject::Native(setter), atom, 1);
            vm.define_accessor(
                url_prototype,
                PropertyKey::Atom(atom),
                JsValue::Ref(function),
                true,
                false,
            );
        }
    }
    install_function(vm, url_prototype, NativeFn::UrlProtoToString);
    install_function(vm, url_prototype, NativeFn::UrlProtoToJson);
    install_tag(vm, url_prototype, "URL");
    let url = install_constructor(vm, global, NativeFn::Url, url_prototype);
    install_function(vm, url, NativeFn::UrlCanParse);
    install_function(vm, url, NativeFn::UrlParse);

    let params_prototype = raw_object(vm, Some(object_prototype));
    vm.session.realm.url_search_params_prototype = params_prototype;
    for native in [
        NativeFn::SearchParamsProtoAppend,
        NativeFn::SearchParamsProtoDelete,
        NativeFn::SearchParamsProtoGet,
        NativeFn::SearchParamsProtoGetAll,
        NativeFn::SearchParamsProtoHas,
        NativeFn::SearchParamsProtoSet,
        NativeFn::SearchParamsProtoSort,
        NativeFn::SearchParamsProtoForEach,
        NativeFn::SearchParamsProtoKeys,
        NativeFn::SearchParamsProtoValues,
        NativeFn::SearchParamsProtoToString,
    ] {
        install_function(vm, params_prototype, native);
    }
    // `[Symbol.iterator]` is the same function as `entries`
    let entries = install_function(vm, params_prototype, NativeFn::SearchParamsProtoEntries);
    vm.session.heap.inc_ref(entries);
    vm.define_with_flags(
        params_prototype,
        PropertyKey::Symbol(WellKnownSymbol::Iterator.id()),
        JsValue::Ref(entries),
        PropFlags::HIDDEN,
    );
    install_getter(vm, params_prototype, "size", NativeFn::SearchParamsProtoSize);
    install_tag(vm, params_prototype, "URLSearchParams");
    install_constructor(vm, global, NativeFn::UrlSearchParams, params_prototype);

    for native in [
        NativeFn::EncodeUriComponent,
        NativeFn::EncodeUri,
        NativeFn::DecodeUriComponent,
        NativeFn::DecodeUri,
    ] {
        install_function(vm, global, native);
    }
}

// === URL ===

/// Parses `input` against an optional `base`, as `new URL(input, base)` does.
fn parse_url(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<Option<Url>> {
    let input = vm.coerce_string(arg(args, 0))?.to_string_lossy();
    let base = match arg(args, 1) {
        JsValue::Undefined => None,
        base => {
            let base = vm.coerce_string(base)?.to_string_lossy();
            match Url::parse(&base) {
                Ok(base) => Some(base),
                Err(_) => return Ok(None),
            }
        }
    };
    // percent-encoding at most triples the input
    vm.tracker().check_allocation(input.len() * 3)?;
    Ok(Url::options().base_url(base.as_ref()).parse(&input).ok())
}

/// A new `URL` object with its linked `searchParams`.
fn new_url(vm: &mut Vm<'_>, url: Url) -> JsValue {
    let pairs = query_pairs(&url);
    let proto = vm.session.realm.url_prototype;
    let id = vm.new_class_object(proto, ObjectClass::Url(Box::new(UrlData { url, params: None })));
    vm.session.heap.inc_ref(id);
    let params_proto = vm.session.realm.url_search_params_prototype;
    let params = vm.new_class_object(
        params_proto,
        ObjectClass::SearchParams(Box::new(SearchParamsData { pairs, url: Some(id) })),
    );
    if let Some(ObjectClass::Url(data)) = vm.object_mut(id).map(|o| &mut o.class) {
        data.params = Some(params);
    }
    JsValue::Ref(id)
}

pub(super) fn url_constructor(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        return Err(vm.type_error("Class constructor URL cannot be invoked without 'new'"));
    }
    if args.is_empty() {
        return Err(vm.type_error("The \"url\" argument must be specified"));
    }
    match parse_url(vm, args)? {
        Some(url) => Ok(new_url(vm, url)),
        None => Err(vm.type_error("Invalid URL")),
    }
}

pub(super) fn can_parse(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    Ok(JsValue::Bool(parse_url(vm, args)?.is_some()))
}

pub(super) fn parse(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    Ok(match parse_url(vm, args)? {
        Some(url) => new_url(vm, url),
        None => JsValue::Null,
    })
}

/// The `URL` a method was called on.
fn this_url(vm: &mut Vm<'_>, this: &JsValue) -> RunResult<HeapId> {
    match this {
        JsValue::Ref(id) if matches!(vm.object(*id).map(|o| &o.class), Some(ObjectClass::Url(_))) => Ok(*id),
        _ => Err(vm.type_error("Value of \"this\" must be of type URL")),
    }
}

fn url_data<'v>(vm: &'v Vm<'_>, id: HeapId) -> &'v UrlData {
    match vm.object(id).map(|o| &o.class) {
        Some(ObjectClass::Url(data)) => data,
        _ => unreachable!("checked by this_url"),
    }
}

/// A component of a URL, as its getter and setter name it.
#[derive(Clone, Copy)]
enum Component {
    Href,
    Origin,
    Protocol,
    Username,
    Password,
    Host,
    Hostname,
    Port,
    Pathname,
    Search,
    Hash,
}

fn read_component(url: &Url, component: Component) -> String {
    match component {
        Component::Href => quirks::href(url).to_owned(),
        Component::Origin => quirks::origin(url),
        Component::Protocol => quirks::protocol(url).to_owned(),
        Component::Username => quirks::username(url).to_owned(),
        Component::Password => quirks::password(url).to_owned(),
        Component::Host => quirks::host(url).to_owned(),
        Component::Hostname => quirks::hostname(url).to_owned(),
        Component::Port => quirks::port(url).to_owned(),
        Component::Pathname => quirks::pathname(url).to_owned(),
        Component::Search => quirks::search(url).to_owned(),
        Component::Hash => quirks::hash(url).to_owned(),
    }
}

/// Applies a setter other than `href`; like the standard's, it ignores a value it cannot apply.
fn write_component(url: &mut Url, component: Component, text: &str) {
    let _ = match component {
        Component::Protocol => quirks::set_protocol(url, text),
        Component::Username => quirks::set_username(url, text),
        Component::Password => quirks::set_password(url, text),
        Component::Host => quirks::set_host(url, text),
        Component::Hostname => quirks::set_hostname(url, text),
        Component::Port => quirks::set_port(url, text),
        Component::Pathname => {
            quirks::set_pathname(url, text);
            Ok(())
        }
        Component::Search => {
            quirks::set_search(url, text);
            Ok(())
        }
        Component::Hash => {
            quirks::set_hash(url, text);
            Ok(())
        }
        Component::Href | Component::Origin => Ok(()),
    };
}

fn get_component(vm: &mut Vm<'_>, this: &JsValue, component: Component) -> RunResult<JsValue> {
    let id = this_url(vm, this)?;
    let text = read_component(&url_data(vm, id).url, component);
    vm.alloc_string(JsString::from_str(&text))
}

/// Runs a setter: an invalid `href` throws, and a new query reaches `searchParams`.
fn set_component(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], component: Component) -> RunResult<JsValue> {
    let id = this_url(vm, this)?;
    let text = vm.coerce_string(arg(args, 0))?.to_string_lossy();
    vm.tracker().check_allocation(text.len() * 3)?;
    let Some(ObjectClass::Url(data)) = vm.object_mut(id).map(|o| &mut o.class) else {
        unreachable!("checked by this_url")
    };
    if let Component::Href = component {
        if quirks::set_href(&mut data.url, &text).is_err() {
            return Err(vm.type_error("Invalid URL"));
        }
    } else {
        write_component(&mut data.url, component, &text);
    }
    if matches!(component, Component::Href | Component::Search) {
        let pairs = query_pairs(&data.url);
        if let Some(params) = data.params
            && let Some(ObjectClass::SearchParams(params)) = vm.object_mut(params).map(|o| &mut o.class)
        {
            params.pairs = pairs;
        }
    }
    Ok(JsValue::Undefined)
}

/// Declares the getter native, and the setter native when there is one, of each component.
macro_rules! url_accessors {
    ($( $component:ident => $get:ident $(, $set:ident)? );* $(;)?) => {
        $(
            pub(super) fn $get(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
                get_component(vm, this, Component::$component)
            }
            $(
                pub(super) fn $set(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
                    set_component(vm, this, args, Component::$component)
                }
            )?
        )*
    };
}

url_accessors! {
    Href => href, set_href;
    Origin => origin;
    Protocol => protocol, set_protocol;
    Username => username, set_username;
    Password => password, set_password;
    Host => host, set_host;
    Hostname => hostname, set_hostname;
    Port => port, set_port;
    Pathname => pathname, set_pathname;
    Search => search, set_search;
    Hash => hash, set_hash;
}

pub(super) fn search_params(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_url(vm, this)?;
    let params = url_data(vm, id).params.expect("a URL is built with its params");
    vm.session.heap.inc_ref(params);
    Ok(JsValue::Ref(params))
}

// === URLSearchParams ===

/// The name-value pairs of a URL's query.
fn query_pairs(url: &Url) -> Vec<(String, String)> {
    url.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// The pairs of an `application/x-www-form-urlencoded` string, a leading `?` dropped.
fn parse_query(text: &str) -> Vec<(String, String)> {
    let text = text.strip_prefix('?').unwrap_or(text);
    form_urlencoded::parse(text.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn serialize_pairs(pairs: &[(String, String)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

pub(super) fn search_params_constructor(
    vm: &mut Vm<'_>,
    _: &JsValue,
    args: &[JsValue],
    construct: bool,
) -> RunResult<JsValue> {
    if !construct {
        return Err(vm.type_error("Class constructor URLSearchParams cannot be invoked without 'new'"));
    }
    let pairs = match arg(args, 0) {
        JsValue::Undefined => Vec::new(),
        JsValue::Ref(id) => init_from_object(vm, *id)?,
        other => {
            let text = vm.coerce_string(other)?.to_string_lossy();
            parse_query(&text)
        }
    };
    let proto = vm.session.realm.url_search_params_prototype;
    let class = ObjectClass::SearchParams(Box::new(SearchParamsData { pairs, url: None }));
    Ok(JsValue::Ref(vm.new_class_object(proto, class)))
}

/// The pairs of an object initializer: another params object, an iterable of
/// `[name, value]` pairs, or a record of own enumerable string keys.
fn init_from_object(vm: &mut Vm<'_>, id: HeapId) -> RunResult<Vec<(String, String)>> {
    if let Some(ObjectClass::SearchParams(data)) = vm.object(id).map(|o| &o.class) {
        return Ok(data.pairs.clone());
    }
    let object = JsValue::Ref(id);
    if vm.is_iterable_object(&object) {
        vm.session.heap.inc_ref(id);
        let items = vm.iterate_to_vec(object)?;
        let mut pairs = Vec::with_capacity(items.len());
        let mut failure = None;
        for item in items {
            if failure.is_some() {
                item.drop_with(&mut vm.session.heap);
                continue;
            }
            match pair_of(vm, item) {
                Ok(pair) => pairs.push(pair),
                Err(err) => failure = Some(err),
            }
        }
        return failure.map_or(Ok(pairs), Err);
    }
    let mut pairs = Vec::new();
    for key in vm.own_keys(id, true) {
        if let PropertyKey::Symbol(_) = key {
            continue;
        }
        let name = vm.key_display(key);
        let value = vm.get(&object, key)?;
        let text = vm.coerce_string(&value);
        value.drop_with(&mut vm.session.heap);
        pairs.push((name, text?.to_string_lossy()));
    }
    Ok(pairs)
}

/// One `[name, value]` entry of an iterable initializer (an owned value).
fn pair_of(vm: &mut Vm<'_>, item: JsValue) -> RunResult<(String, String)> {
    let parts = if let JsValue::Ref(_) = item {
        vm.iterate_to_vec(item)?
    } else {
        item.drop_with(&mut vm.session.heap);
        Vec::new()
    };
    let pair = match parts.as_slice() {
        [name, value] => Some(
            vm.coerce_string(name)
                .and_then(|name| Ok((name, vm.coerce_string(value)?))),
        ),
        _ => None,
    };
    for part in parts {
        part.drop_with(&mut vm.session.heap);
    }
    match pair {
        Some(pair) => pair.map(|(name, value)| (name.to_string_lossy(), value.to_string_lossy())),
        None => Err(vm.type_error("Each query pair must be an iterable [name, value] tuple")),
    }
}

/// The params object a method was called on.
fn this_params(vm: &mut Vm<'_>, this: &JsValue) -> RunResult<HeapId> {
    match this {
        JsValue::Ref(id) if matches!(vm.object(*id).map(|o| &o.class), Some(ObjectClass::SearchParams(_))) => Ok(*id),
        _ => Err(vm.type_error("Value of \"this\" must be of type URLSearchParams")),
    }
}

fn params_data<'v>(vm: &'v Vm<'_>, id: HeapId) -> &'v SearchParamsData {
    match vm.object(id).map(|o| &o.class) {
        Some(ObjectClass::SearchParams(data)) => data,
        _ => unreachable!("checked by this_params"),
    }
}

/// Applies `change` to the pairs, then rewrites the linked URL's query.
fn update_params(vm: &mut Vm<'_>, id: HeapId, change: impl FnOnce(&mut Vec<(String, String)>)) {
    let Some(ObjectClass::SearchParams(data)) = vm.object_mut(id).map(|o| &mut o.class) else {
        unreachable!("checked by this_params")
    };
    change(&mut data.pairs);
    let Some(url) = data.url else { return };
    let query = serialize_pairs(&data.pairs);
    if let Some(ObjectClass::Url(data)) = vm.object_mut(url).map(|o| &mut o.class) {
        data.url.set_query((!query.is_empty()).then_some(query.as_str()));
    }
}

/// The string arguments a method requires, or Node's missing-argument error.
fn string_args<const N: usize>(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<[String; N]> {
    if args.len() < N {
        let message = if N == 1 {
            "The \"name\" argument must be specified"
        } else {
            "The \"name\" and \"value\" arguments must be specified"
        };
        return Err(vm.type_error(message));
    }
    let mut out: [String; N] = array::from_fn(|_| String::new());
    for (slot, value) in out.iter_mut().zip(args) {
        *slot = vm.coerce_string(value)?.to_string_lossy();
    }
    Ok(out)
}

/// The optional `value` argument of `has` and `delete`.
fn optional_value(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<Option<String>> {
    match arg(args, 1) {
        JsValue::Undefined => Ok(None),
        value => Ok(Some(vm.coerce_string(value)?.to_string_lossy())),
    }
}

pub(super) fn append(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let [name, value] = string_args(vm, args)?;
    update_params(vm, id, |pairs| pairs.push((name, value)));
    Ok(JsValue::Undefined)
}

pub(super) fn delete(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let [name] = string_args(vm, args)?;
    let value = optional_value(vm, args)?;
    update_params(vm, id, |pairs| {
        pairs.retain(|(k, v)| *k != name || value.as_ref().is_some_and(|value| v != value));
    });
    Ok(JsValue::Undefined)
}

pub(super) fn get(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let [name] = string_args(vm, args)?;
    let found = params_data(vm, id)
        .pairs
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, v)| JsString::from_str(v));
    match found {
        Some(value) => vm.alloc_string(value),
        None => Ok(JsValue::Null),
    }
}

pub(super) fn get_all(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let [name] = string_args(vm, args)?;
    let found: Vec<JsString> = params_data(vm, id)
        .pairs
        .iter()
        .filter(|(k, _)| *k == name)
        .map(|(_, v)| JsString::from_str(v))
        .collect();
    strings_array(vm, found)
}

/// An array of new strings.
fn strings_array(vm: &mut Vm<'_>, strings: Vec<JsString>) -> RunResult<JsValue> {
    let mut items = Vec::with_capacity(strings.len());
    for string in strings {
        match vm.alloc_string(string) {
            Ok(item) => items.push(item),
            Err(err) => {
                for item in items {
                    item.drop_with(&mut vm.session.heap);
                }
                return Err(err);
            }
        }
    }
    vm.new_array(items)
}

pub(super) fn has(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let [name] = string_args(vm, args)?;
    let value = optional_value(vm, args)?;
    let found = params_data(vm, id)
        .pairs
        .iter()
        .any(|(k, v)| *k == name && value.as_ref().is_none_or(|value| v == value));
    Ok(JsValue::Bool(found))
}

pub(super) fn set(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let [name, value] = string_args(vm, args)?;
    update_params(vm, id, |pairs| match pairs.iter().position(|(k, _)| *k == name) {
        Some(first) => {
            pairs[first].1 = value;
            let mut index = 0;
            pairs.retain(|(k, _)| {
                let keep = index <= first || *k != name;
                index += 1;
                keep
            });
        }
        None => pairs.push((name, value)),
    });
    Ok(JsValue::Undefined)
}

/// `sort()`: a stable sort by name, comparing UTF-16 code units.
pub(super) fn sort(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    update_params(vm, id, |pairs| {
        pairs.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    });
    Ok(JsValue::Undefined)
}

/// `forEach(callback, thisArg)`: re-reads the pairs on every step, so the
/// callback sees its own changes.
pub(super) fn for_each(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let callback = arg(args, 0);
    require_callable(vm, callback)?;
    let mut index = 0;
    while let Some((name, value)) = params_data(vm, id).pairs.get(index).cloned() {
        let value = vm.alloc_string(JsString::from_str(&value))?;
        let name = match vm.alloc_string(JsString::from_str(&name)) {
            Ok(name) => name,
            Err(err) => {
                value.drop_with(&mut vm.session.heap);
                return Err(err);
            }
        };
        vm.session.heap.inc_ref(id);
        let callee = callback.clone_with_heap(&vm.session.heap);
        let this_arg = arg(args, 1).clone_with_heap(&vm.session.heap);
        let result = vm.call(callee, this_arg, vec![value, name, JsValue::Ref(id)])?;
        result.drop_with(&mut vm.session.heap);
        index += 1;
    }
    Ok(JsValue::Undefined)
}

/// An iterator over a snapshot of the pairs.
fn pairs_iterator(vm: &mut Vm<'_>, this: &JsValue, kind: IterKind) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let pairs = params_data(vm, id).pairs.clone();
    let array = match kind {
        IterKind::Keys => strings_array(vm, pairs.iter().map(|(k, _)| JsString::from_str(k)).collect())?,
        IterKind::Values => strings_array(vm, pairs.iter().map(|(_, v)| JsString::from_str(v)).collect())?,
        IterKind::Entries => {
            let mut items = Vec::with_capacity(pairs.len());
            for (name, value) in &pairs {
                let pair = strings_array(vm, vec![JsString::from_str(name), JsString::from_str(value)]);
                match pair {
                    Ok(pair) => items.push(pair),
                    Err(err) => {
                        for item in items {
                            item.drop_with(&mut vm.session.heap);
                        }
                        return Err(err);
                    }
                }
            }
            vm.new_array(items)?
        }
    };
    let JsValue::Ref(array) = array else {
        unreachable!("an array is an object")
    };
    let iterator = vm.array_iterator(array, IterKind::Values);
    vm.session.heap.dec_ref(array);
    Ok(iterator)
}

pub(super) fn keys(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    pairs_iterator(vm, this, IterKind::Keys)
}

pub(super) fn values(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    pairs_iterator(vm, this, IterKind::Values)
}

pub(super) fn entries(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    pairs_iterator(vm, this, IterKind::Entries)
}

pub(super) fn size(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    Ok(JsValue::Number(params_data(vm, id).pairs.len() as f64))
}

pub(super) fn params_to_string(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_params(vm, this)?;
    let text = serialize_pairs(&params_data(vm, id).pairs);
    vm.alloc_string(JsString::from_str(&text))
}

pub(super) fn url_to_string(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    get_component(vm, this, Component::Href)
}

/// Node's `console.log` lines for a URL or a params object, `None` for other classes.
pub(crate) fn inspect_entries(vm: &Vm<'_>, class: &ObjectClass, quote: impl Fn(&str) -> String) -> Option<Vec<String>> {
    let pair_lines = |pairs: &[(String, String)]| -> Vec<String> {
        pairs
            .iter()
            .map(|(k, v)| format!("{} => {}", quote(k), quote(v)))
            .collect()
    };
    match class {
        ObjectClass::Url(data) => {
            let url = &data.url;
            let params = match data.params.and_then(|params| vm.object(params)).map(|o| &o.class) {
                Some(ObjectClass::SearchParams(params)) if !params.pairs.is_empty() => {
                    format!("URLSearchParams {{ {} }}", pair_lines(&params.pairs).join(", "))
                }
                _ => "URLSearchParams {}".to_owned(),
            };
            let mut lines: Vec<String> = [
                ("href", Component::Href),
                ("origin", Component::Origin),
                ("protocol", Component::Protocol),
                ("username", Component::Username),
                ("password", Component::Password),
                ("host", Component::Host),
                ("hostname", Component::Hostname),
                ("port", Component::Port),
                ("pathname", Component::Pathname),
                ("search", Component::Search),
            ]
            .into_iter()
            .map(|(name, component)| format!("{name}: {}", quote(&read_component(url, component))))
            .collect();
            lines.push(format!("searchParams: {params}"));
            lines.push(format!("hash: {}", quote(&read_component(url, Component::Hash))));
            Some(lines)
        }
        ObjectClass::SearchParams(data) => Some(pair_lines(&data.pairs)),
        _ => None,
    }
}

/// The `href` a URL crosses to the host as, which is what `JSON.stringify` gives.
pub(crate) fn host_string(class: &ObjectClass) -> Option<String> {
    match class {
        ObjectClass::Url(data) => Some(data.url.as_str().to_owned()),
        _ => None,
    }
}

// === URI functions ===

/// The characters `encodeURIComponent` leaves alone besides ASCII letters and digits.
const UNRESERVED: &[u8] = b"-_.!~*'()";
/// What `encodeURI` also keeps, and `decodeURI` leaves escaped.
const RESERVED: &[u8] = b";/?:@&=+$,#";

fn uri_malformed(vm: &mut Vm<'_>) -> Throw {
    vm.throw_error(ErrorKind::UriError, "URI malformed")
}

/// Percent-encodes the UTF-8 of every code point outside the kept set; a lone
/// surrogate is a `URIError`.
fn encode(vm: &mut Vm<'_>, args: &[JsValue], keep_reserved: bool) -> RunResult<JsValue> {
    let units = vm.coerce_string(arg(args, 0))?.to_units();
    let kept = |c: char| {
        u8::try_from(c).is_ok_and(|byte| {
            byte.is_ascii_alphanumeric() || UNRESERVED.contains(&byte) || (keep_reserved && RESERVED.contains(&byte))
        })
    };
    let mut chars = Vec::with_capacity(units.len());
    for decoded in char::decode_utf16(units.iter().copied()) {
        match decoded {
            Ok(c) => chars.push(c),
            Err(_) => return Err(uri_malformed(vm)),
        }
    }
    let length: usize = chars.iter().map(|&c| if kept(c) { 1 } else { 3 * c.len_utf8() }).sum();
    vm.tracker().check_allocation(length)?;
    let mut out = String::with_capacity(length);
    for c in chars {
        if kept(c) {
            out.push(c);
            continue;
        }
        let mut buffer = [0; 4];
        for byte in c.encode_utf8(&mut buffer).bytes() {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    vm.alloc_string(JsString::from_str(&out))
}

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// The byte a `%XX` escape at `at` spells.
fn hex_byte(units: &[u16], at: usize) -> Option<u8> {
    let digit = |unit: u16| char::from_u32(u32::from(unit))?.to_digit(16);
    if *units.get(at)? != u16::from(b'%') {
        return None;
    }
    let high = digit(*units.get(at + 1)?)?;
    let low = digit(*units.get(at + 2)?)?;
    u8::try_from(high * 16 + low).ok()
}

/// Decodes `%XX` escapes of UTF-8 sequences; `decodeURI` leaves an escaped
/// reserved character escaped.
fn decode(vm: &mut Vm<'_>, args: &[JsValue], keep_reserved: bool) -> RunResult<JsValue> {
    let units = vm.coerce_string(arg(args, 0))?.to_units();
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        if units[i] != u16::from(b'%') {
            out.push(units[i]);
            i += 1;
            continue;
        }
        let start = i;
        let Some(first) = hex_byte(&units, i) else {
            return Err(uri_malformed(vm));
        };
        i += 3;
        if first < 0x80 {
            if keep_reserved && RESERVED.contains(&first) {
                out.extend_from_slice(&units[start..i]);
            } else {
                out.push(u16::from(first));
            }
            continue;
        }
        let len = match first.leading_ones() {
            2..=4 => first.leading_ones() as usize,
            _ => return Err(uri_malformed(vm)),
        };
        let mut bytes = vec![first];
        for _ in 1..len {
            match hex_byte(&units, i) {
                Some(byte) if byte & 0xC0 == 0x80 => bytes.push(byte),
                _ => return Err(uri_malformed(vm)),
            }
            i += 3;
        }
        let Ok(text) = str::from_utf8(&bytes) else {
            return Err(uri_malformed(vm));
        };
        out.extend(text.encode_utf16());
    }
    vm.alloc_string(JsString::from_units(&out))
}

pub(super) fn encode_uri_component(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    encode(vm, args, false)
}

pub(super) fn encode_uri(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    encode(vm, args, true)
}

pub(super) fn decode_uri_component(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    decode(vm, args, false)
}

pub(super) fn decode_uri(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    decode(vm, args, true)
}
