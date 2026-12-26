# `types`

The module does not provide `AsyncGeneratorType`, `CapsuleType`, `CellType`, `ClassMethodDescriptorType`,
`CodeType`, `DynamicClassAttribute`, `FrameLocalsProxyType`, `FrameType`, `GetSetDescriptorType`,
`LazyImportType`, `MemberDescriptorType`, `MethodDescriptorType`, `MethodType`, `MethodWrapperType`, `SimpleNamespace`,
`TracebackType`, `WrapperDescriptorType` or `coroutine()`.
The type checker retains the upstream `types` stub because other stubs depend on its declarations, so it can
accept names and constructors that are missing at runtime.

`EllipsisType`, `NoneType`, `NotImplementedType` and `ModuleType` cannot be called to construct values as they can in CPython.
Use `...`, `None` or `NotImplemented` rather than calling their types.
See [typing.md](typing.md#runtime-generic-aliases) for differences in generic aliases and unions.

## `MappingProxyType`

`types.MappingProxyType(mapping)` accepts a `dict`, including a `defaultdict` or `Counter`, or another
`mappingproxy`.
Any other mapping, such as an instance of a class defining `keys()` and `__getitem__`, raises
`TypeError: mappingproxy() argument must be a mapping, not <type>`.
See [classes.md](classes.md) for `cls.__dict__`, which is also a `mappingproxy`.

- A proxy of a proxy reads the inner proxy's mapping directly, so it reprs as `mappingproxy({...})`, where CPython
    nests `mappingproxy(mappingproxy({...}))`.
- A missing key of a proxied `defaultdict` raises `KeyError`, where CPython calls its `default_factory` and inserts
    the result.
- There is no `__reversed__` method, as on `dict`, though `reversed(proxy)` works.

`new_class()` and `prepare_class()` are subject to Monty's [class limitations](classes.md#inheritance),
including restrictions on metaclass overrides.
`resolve_bases()` traverses its argument once, so it can resolve entries from a one-shot iterator that CPython exhausts
when it copies the bases.
`get_original_bases()` can return an inherited `__orig_bases__` attribute; CPython only checks the class's own namespace.
