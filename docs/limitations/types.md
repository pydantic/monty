---
description: "Which names Monty leaves out of Python's types module, such as MethodType and SimpleNamespace, and how its class helpers differ from CPython."
---

# `types`

The module does not provide `AsyncGeneratorType`, `CapsuleType`, `CellType`, `ClassMethodDescriptorType`,
`CodeType`, `DynamicClassAttribute`, `FrameLocalsProxyType`, `FrameType`, `GetSetDescriptorType`,
`LazyImportType`, `MappingProxyType`, `MemberDescriptorType`, `MethodDescriptorType`, `MethodType`, `MethodWrapperType`, `SimpleNamespace`,
`TracebackType`, `WrapperDescriptorType` or `coroutine()`.
The type checker retains the upstream `types` stub because other stubs depend on its declarations, so it can
accept names and constructors that are missing at runtime.

`EllipsisType`, `NoneType`, `NotImplementedType` and `ModuleType` cannot be called to construct values as they can in CPython.
Use `...`, `None` or `NotImplemented` rather than calling their types.
See [typing.md](typing.md#runtime-generic-aliases) for differences in generic aliases and unions.

`new_class()` and `prepare_class()` are subject to Monty's [class limitations](classes.md#inheritance),
including restrictions on metaclass overrides.
`resolve_bases()` traverses its argument once, so it can resolve entries from a one-shot iterator that CPython exhausts
when it copies the bases.
`get_original_bases()` can return an inherited `__orig_bases__` attribute; CPython only checks the class's own namespace.
