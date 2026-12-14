use monty_types::{CompileOptions, ResourceTracker};

use super::*;
use crate::{
    defer_drop_mut,
    exception_private::ExceptionValue,
    hash::identity_hash,
    heap::{DropGuard, HeapData, TrackedHeap},
    heap_data::CellValue,
    intern::{BytesId, CompileInterns, LongIntId, StringId},
    modules::math::MathFunctions,
    run::Executor,
    types::{
        Bytes, List,
        property::ZeroArgOsProperty,
        str::{InlineStr, allocate_string_on_heap},
    },
};

struct TestIds {
    string: StringId,
    bytes: BytesId,
    integer: LongIntId,
    function: FunctionId,
}

fn with_vm(test: impl for<'h> FnOnce(&mut VM<'h>, TestIds)) {
    let mut executor = Executor::new(
        "def example():\n    return 1".to_owned(),
        "test.py",
        Vec::new(),
        CompileOptions::default(),
    )
    .unwrap();
    let ids = {
        let mut interns = CompileInterns::direct(&mut executor.tables.interns);
        TestIds {
            string: interns.intern("aé🐍b"),
            bytes: interns.intern_bytes(b"a\0\xff"),
            integer: interns.intern_long_int(BigInt::from(1_u128 << 100)),
            function: FunctionId::from_index(0),
        }
    };
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    executor.program.with_test_vm(&mut heap, &mut executor.tables, |vm| {
        test(vm, ids);
    });
}

#[test]
fn hashes_match_across_storage_representations() {
    with_vm(|vm, ids| {
        let values = vec![
            Value::Undefined,
            Value::Ellipsis,
            Value::NotImplemented,
            Value::None,
            Value::Bool(true),
            Value::Float(1.25),
            Value::from(BuiltinsFunctions::Len),
            Value::from(Type::ValueError),
            Value::from(Type::List),
            Value::from(Type::Type),
            Value::ModuleFunction(ModuleFunctions::Math(MathFunctions::Sqrt)),
            Value::DefFunction(ids.function),
            Value::Marker(Marker(StaticStrings::Optional)),
            Value::Property(Property::Os(ZeroArgOsProperty::GetEnviron)),
            Value::Int(42),
            Value::InternLongInt(ids.integer),
            LongInt::new(BigInt::from(1_u128 << 100)).into_value(vm.heap),
            Value::InternString(ids.string),
            Value::InlineString(InlineStr::new("aé🐍b").unwrap()),
            allocate_string_on_heap("aé🐍b", vm.heap),
            Value::InternBytes(ids.bytes),
            Bytes::allocate(b"a\0\xff".to_vec(), vm.heap),
        ];
        defer_drop!(values, vm);
        let hashes = values
            .iter()
            .map(|value| value.py_hash(vm).unwrap().unwrap())
            .collect::<Vec<_>>();
        let [
            ..,
            intern_int,
            heap_int,
            intern_str,
            inline_str,
            heap_str,
            intern_bytes,
            heap_bytes,
        ] = hashes.as_slice()
        else {
            unreachable!()
        };
        assert_eq!(intern_int, heap_int);
        assert_eq!(intern_str, inline_str);
        assert_eq!(intern_str, heap_str);
        assert_eq!(intern_bytes, heap_bytes);
    });
}

#[test]
fn identity_and_unsupported_hash_protocols() {
    with_vm(|vm, _| {
        let cell_id = vm.heap.allocate(HeapData::Cell(CellValue(Value::None)));
        let cell = Value::Ref(cell_id);
        defer_drop!(cell, vm);
        assert_eq!(cell.py_hash(vm).unwrap(), Some(identity_hash(cell_id)));

        let exception = ExceptionValue::allocate(SimpleException::new(ExcType::ValueError, None), vm.heap);
        defer_drop!(exception, vm);
        assert_eq!(exception.py_hash(vm).unwrap(), None);
    });
}

#[test]
fn native_method_descriptor_preserves_its_value_semantics() {
    with_vm(|vm, _| {
        let name = PyStr::Interned(vm.interns.intern_static(StaticStrings::Append));
        let descriptor = Type::List.class_getattr(&name, vm).unwrap();
        defer_drop!(descriptor, vm);
        let copy = descriptor.clone_with_heap(vm.heap);
        defer_drop!(copy, vm);
        assert_eq!(copy.py_type(vm), Type::MethodDescriptor);
        assert_eq!(descriptor.py_type_heap(vm.heap), Type::MethodDescriptor);
        assert!(copy.py_identity() == descriptor.id());
        assert!(copy.py_hash(vm).unwrap().is_some());
        assert_eq!(copy.py_eq_impl(descriptor, vm).unwrap(), Some(true));
        assert_eq!(copy.py_eq_impl(&Value::None, vm).unwrap(), None);
    });
}

#[test]
fn normalized_iterators_retain_their_source_and_preserve_items() {
    with_vm(|vm, ids| {
        let values = vec![
            Value::InternString(ids.string),
            Value::InlineString(InlineStr::new("aé🐍b").unwrap()),
            allocate_string_on_heap("aé🐍b", vm.heap),
            Value::InternBytes(ids.bytes),
            Bytes::allocate(b"a\0\xff".to_vec(), vm.heap),
        ];
        defer_drop_mut!(values, vm);
        while let Some(value) = values.pop() {
            let mut owner = DropGuard::new(value, vm);
            let (value, vm) = owner.as_parts_mut();
            assert!(value.py_is_iterable(vm));
            assert!(!value.py_is_iterator(vm));
            let (expected, iterator_type, bytes): (Vec<String>, _, _) = if let Some(text) = value.as_str(vm) {
                (text.chars().map(|c| c.to_string()).collect(), Type::StrIterator, false)
            } else {
                (
                    value.as_bytes(vm).unwrap().iter().map(u8::to_string).collect(),
                    Type::BytesIterator,
                    true,
                )
            };
            let iterator = value.py_iter(vm).unwrap().require_synchronous(vm).unwrap();
            let (value, vm) = owner.into_parts();
            value.drop_with(vm);
            defer_drop_mut!(iterator, vm);
            assert_eq!(iterator.py_type(vm), iterator_type);
            assert!(iterator.py_is_iterator(vm));
            let mut actual = Vec::new();
            while let Some(item) = iterator.read(vm).py_next(vm).unwrap() {
                defer_drop!(item, vm);
                actual.push(if bytes {
                    let Value::Int(byte) = item else {
                        panic!("bytes must yield integers")
                    };
                    byte.to_string()
                } else {
                    item.as_str(vm).unwrap().to_owned()
                });
            }
            assert_eq!(actual, expected);
        }
    });
}

#[test]
fn unsupported_protocols_report_errors_and_release_owned_arguments() {
    with_vm(|vm, _| {
        let payload_id = vm.heap.allocate(HeapData::List(List::new(Vec::new())));
        {
            let payload = Value::Ref(payload_id);
            defer_drop!(payload, vm);
            let subjects = vec![Value::None, Value::InlineString(InlineStr::new("text").unwrap())];
            defer_drop_mut!(subjects, vm);
            let name = PyStr::Inline(InlineStr::new("missing").unwrap());
            for view in subjects {
                assert!(!view.py_is_context_manager(vm));
                assert!(view.py_enter(vm).err().unwrap().is_catchable(ExcType::AttributeError));
                assert!(
                    view.py_exit(vm, None)
                        .err()
                        .unwrap()
                        .is_catchable(ExcType::AttributeError)
                );
                assert!(view.py_next(vm).err().unwrap().is_catchable(ExcType::TypeError));
                if matches!(view, Value::None) {
                    assert!(view.py_iter(vm).err().unwrap().is_catchable(ExcType::TypeError));
                }
                assert!(PyTrait::py_getattr(view, &name, vm).unwrap().is_none());
                assert!(
                    view.py_call(ArgValues::One(payload.clone_with_heap(vm)), vm)
                        .err()
                        .unwrap()
                        .is_catchable(ExcType::TypeError)
                );
                assert!(
                    view.py_setitem(payload.clone_with_heap(vm), payload.clone_with_heap(vm), vm)
                        .err()
                        .unwrap()
                        .is_catchable(ExcType::TypeError)
                );
                assert!(
                    view.py_set_attr(&name, payload.clone_with_heap(vm), vm)
                        .err()
                        .unwrap()
                        .is_catchable(ExcType::AttributeError)
                );
            }
        }
        // A leaked argument clone would keep this slot alive after its original owner is dropped.
        assert!(vm.heap.read_ptr(payload_id).try_entry(vm.heap).is_none());
    });
}

#[test]
fn owned_views_preserve_storage_and_release_readers() {
    fn round_trip<'h, T: owned::ValueView<'h>>(value: Value, vm: &mut VM<'h>, inspect: impl FnOnce(&T, &VM<'h>)) {
        assert_eq!(mem::size_of::<Owned<T>>(), mem::size_of::<T>());
        let identity = value.id();
        let id = value.ref_id();
        let view = value.try_into_view::<T>(vm).unwrap();
        inspect(&view, vm);
        let value = view.into_value();
        assert!(value.id() == identity);
        value.drop_with(vm);
        if let Some(id) = id {
            assert!(vm.heap.read_ptr(id).try_entry(vm.heap).is_none());
        }
    }

    with_vm(|vm, ids| {
        for value in [
            Value::Int(-7),
            Value::InternLongInt(ids.integer),
            LongInt::new(BigInt::from(1_u128 << 100)).into_value(vm.heap),
        ] {
            let expected = value.as_long_int(vm).cloned().unwrap_or_else(|| BigInt::from(-7));
            round_trip::<PyInt>(value, vm, |int, vm| assert_eq!(*int.as_bigint(vm), expected));
        }
        for value in [
            Value::InlineString(InlineStr::new("aé🐍b").unwrap()),
            Value::InternString(ids.string),
            allocate_string_on_heap("aé🐍b", vm.heap),
        ] {
            round_trip::<PyStr>(value, vm, |text, vm| assert_eq!(text.as_str(vm), "aé🐍b"));
        }
        for value in [
            Value::InternBytes(ids.bytes),
            Bytes::allocate(b"a\0\xff".to_vec(), vm.heap),
        ] {
            round_trip::<PyBytes>(value, vm, |bytes, vm| assert_eq!(bytes.as_slice(vm), b"a\0\xff"));
        }
    });
}

#[test]
fn failed_projections_return_the_owner_and_cleanup_releases_the_last_reference() {
    with_vm(|vm, _| {
        let value = Bytes::allocate(vec![1, 2, 3], vm.heap);
        let id = value.ref_id().unwrap();
        let Err(value) = value.try_into_view::<PyInt>(vm) else {
            panic!("bytes accepted as int")
        };
        let Err(value) = value.try_into_view::<PyStr>(vm) else {
            panic!("bytes accepted as str")
        };
        let bytes = value.try_into_view::<PyBytes>(vm).unwrap();
        assert_eq!(bytes.as_slice(vm), &[1, 2, 3]);
        bytes.drop_with(vm);
        assert!(vm.heap.read_ptr(id).try_entry(vm.heap).is_none());
    });
}
