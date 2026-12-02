# Classes

Sandboxed Python code in Monty can define simple classes. A `class`
statement with instance methods, `__init__`, `__eq__`, `__repr__`/`__str__`,
and class variables works. The class body has a real scope (like CPython's
class-body code object), so class variables may be arbitrary expressions
and may reference earlier class variables:

```python test="skip"
class Foo:
    count = 0

    def __init__(self, a: int) -> None:
        self.a = a

    def bar(self) -> int:
        return self.a * 2

    def __repr__(self) -> str:
        return f'Foo(a={self.a})'
```

See `test_cases/class__basic.py` and `test_cases/class__repr.py`.

The host can also send its own class instances in (wrapped in a
`ClassInstance` policy wrapper) and namedtuple values; those are a separate
mechanism whose method calls and lazy attribute lookups dispatch back to the
host, routed by the wrapper's uuid (see `test_cases/dataclass__basic.py`
and "Host class instances" below).

## Supported surface

Listed to bound what the divergences below apply to. Working,
CPython-matching features: instance methods, `__init__` (full parameter
shapes), instance and class attribute get/set (including `setattr(Foo, ...)`
and function-attributes-become-methods), bound methods, class variables
(arbitrary expressions, evaluated in a real suspendable class-body scope),
nested class definitions,
class and method decorators (including `property`, `classmethod`, and `staticmethod`),
`__repr__`/`__str__`/`__enter__`/`__exit__`/`__eq__`/`__hash__` dispatch,
`__bool__`/`__len__`, `__call__`, `__getitem__`/`__setitem__`/`__delitem__`, unary `+`/`-`, and binary numeric operators
(including `@`, `divmod()` and `pow()`) with their reflected forms,
`obj.__class__`, `Foo.__name__`, `Foo.__qualname__`, `Foo.__module__`/`obj.__module__`, `Foo.__doc__`/`obj.__doc__`,
`Foo.__annotations__` (evaluated lazily, see [typing.md](typing.md#annotations)),
`type(obj)`/`isinstance(obj, Foo)`, and the 3-arg
`type()` constructor. The `__enter__`/`__exit__` divergences are in
[with.md](with.md).

Classes can inherit from other classes and from `object`, singly or with
multiple bases. The MRO is CPython's C3 linearisation (`__mro__`, `mro()`,
`__bases__`), and inherited methods, class variables and dunders resolve through
it. `isinstance`, `issubclass`,
`__new__`, `__init_subclass__` with class keyword arguments, and the
subclass-first rule for reflected operators and `==` all follow CPython.
`super()` searches that same MRO and binds descriptors to the receiver and its most-derived class.

## Inheritance

- **Only classes and `object` can be bases.** Subclassing a native type CPython
    allows (`int`, `list`, `dict`, `Exception`, `ValueError`, `datetime.date`, a
    `namedtuple` class, a host class, ...) raises
    `TypeError: Monty does not support subclassing 'int': classes can only inherit from classes defined in Python and object`.
    Types CPython refuses (`bool`, `range`, ...) raise CPython's
    `type 'bool' is not an acceptable base type`. In particular there are no
    user-defined exception classes yet (see [exceptions.md](exceptions.md)).
- **`super` uses the actual type of its receiver.** Unlike CPython, it does not fall back to a receiver's overridden `__class__` attribute.
    Unbound `super` objects do not act as descriptors when stored on a class, and `super.__get__` is not exposed.
- **No metaclasses**: `class Foo(metaclass=M)` and `**kwargs` unpacking in a
    class statement are rejected at parse time.
- **`__bases__` cannot be reassigned**: `Foo.__bases__ = (...)` and
    `Foo.__class__ = ...` raise `TypeError: type controls __class__ and __bases__`.
    CPython allows a compatible `__bases__` assignment.
- **`object`'s members are builtin functions**: `Foo.__init__` for a class
    without its own reads as `<built-in function object.__init__>`, where CPython
    shows `<slot wrapper '__init__' of 'object' objects>`. Only `__init__`,
    `__new__`, `__init_subclass__` and `__setattr__` come from `object`; its
    other dunders (`__repr__`, `__eq__`, `__hash__`, ...) raise `AttributeError`
    when looked up explicitly (`object.__repr__`, `Foo.__eq__`).
- **`__new__` and `__init_subclass__` cannot suspend**: they run to completion
    synchronously, so one that calls an external/OS function raises rather than
    yielding to the host. `__init__` still can.

## Dynamic class creation — `type(name, bases, dict)`

The 3-arg `type()` form creates classes at runtime with CPython's validation
order and error wording, but with these divergences:

- **`bases` follows the class-statement rules** in "Inheritance" above. A base
    that is not a type raises CPython's metaclass-conflict message, since Monty
    has no metaclass to consult.
- Only `__doc__`, `__module__` (and `__hash__ = None` beside an `__eq__`) are synthesized into
    the namespace when absent, matching CPython. `Foo.__qualname__` resolves to `Foo.__name__` unless bound in the
    namespace. CPython also exposes `__dict__`, `__weakref__`, etc.; those attributes raise `AttributeError`
    in Monty, as for compiled classes.
- **Non-string namespace keys raise `TypeError`**
    (`non-string key (int) in the namespace of class 'A'`). CPython accepts
    them with only a `RuntimeWarning`; Monty has no warnings machinery, so it
    raises rather than silently accepting.

## Divergences from CPython

- **Default `repr`** (no user `__repr__`) is `<Foo object at 0x..>` using the
    **bare** class name, where CPython uses the qualified name
    `<module.Foo object at 0x..>`.
- **`__init__`/method argument-count errors** name the method without the
    class qualifier, e.g. `__init__() missing 1 required positional argument: 'y'`, where CPython says
    `Foo.__init__() missing ...`.
- **`type(obj)`** returns the class object (so identity works), but its own
    `repr` is `<class 'Foo'>` with the bare name; CPython qualifies it.
- **Python-defined bound methods report `function`, not `method`.** `type(obj.method)` is
    `<class 'function'>` where CPython says `<class 'method'>`; Monty has no
    dedicated `method` type.
- **Ordering comparisons on instances raise, but a user `__lt__`/`__gt__`/… is
    not dispatched.** `a < b` on instances of a class with no comparison dunders
    raises `TypeError: '<' not supported between instances of 'Foo' and 'Foo'`
    (matching CPython). A class that *defines* `__lt__` etc. still raises: those
    dunders are not dispatched (see the not-dispatched dunder list below).
- **`__repr__`/`__str__` cannot suspend**: they are run to completion
    synchronously, so a `__repr__`/`__str__` that calls an external/OS function
    raises rather than yielding to the host. `__init__` and regular methods
    *can* suspend on external/OS calls.
- **Only a plain-function `__init__` can suspend.** When `__init__` is bound to
    something else (a builtin, another class, a bound method, ...), it is called
    with CPython's descriptor-binding semantics (no `self` prepended unless it is
    a plain function) and CPython's `None`-return contract is enforced, but it
    runs to completion synchronously, so it cannot yield to the host, and an
    external-function `__init__` raises `NotImplementedError` rather than
    suspending.
- **`__eq__`/`__hash__` cannot suspend**: like `__repr__`/`__str__`, they run synchronously.
    An external or OS call raises rather than yielding to the host.
    Native index consumers (such as subscripting and `range()`) also require a synchronous `__index__`.
    Length-result coercion is an exception: its `__index__` can suspend wherever the length hook can.
- **Arithmetic, conversion, rounding and subscript dunders cannot suspend.**
    `__neg__`, `__pos__`, `__abs__`, `__invert__`, `__int__`, `__float__`, `__round__`, `__floor__`, `__ceil__`,
    `__trunc__`, binary numeric dunders (including reflected forms), and `__getitem__`, `__setitem__` and `__delitem__`
    run synchronously.
    An external or OS call raises `NotImplementedError` rather than yielding to the host.
    `__call__` uses the ordinary suspendable call path.
- **Native consumers require synchronous length and truth hooks.**
    Inside native algorithms such as `any()`, `all()`, container comparisons, `random` sequence operations and the native fast path for `filter(None, iterable)`,
    an external or OS call from `__bool__`, `__len__` or its `__index__` conversion raises `NotImplementedError` at that call site.
    Direct `len()` and `bool()` calls, conditions, boolean operators, assertions, comparison-result truth tests and context-manager suppression can suspend.
- **Length limits are fixed at signed 64 bits**, including on 32-bit WebAssembly.
    CPython uses its platform's `Py_ssize_t` width.
- **Python-defined bound methods compare and hash by identity**: each `obj.method` access
    creates a fresh object, so `obj.method == obj.method` is `False` and two
    accesses hash differently. CPython compares/hashes bound methods by
    `(instance, func)`, making separate accesses equal.
- **Python-defined bound-method `repr`** is the bare `<bound method>`; CPython renders
    `<bound method Foo.m of <__main__.Foo object at 0x..>>`.
- **Assigning `Foo.__name__`** stores an ordinary class member. Unlike CPython,
    where `type.__name__` is a metaclass descriptor whose setter renames the
    class, it does not rename the class, so `Foo.__name__` reads and `repr(Foo)`
    keep the original name while instances see the member. `Foo.__qualname__`
    defaults to the bare class name (not a dotted path for nested classes) unless
    `__qualname__` is bound in the class's own namespace.
- **Recursive/deep `__repr__`/`__str__` raises `RecursionError` earlier than
    CPython.** A `__repr__` (or `__str__`) that reprs `self`, or a deep chain of
    instances whose reprs nest (e.g. a long linked list), re-enters the
    interpreter on the native Rust call stack once per nesting level, unlike
    ordinary Python-level recursion, which lives on a heap-allocated frame stack
    and is bounded at 1000 by the normal recursion limit. A native stack overflow
    would abort the native process (the caller for direct Rust use, otherwise the worker) or trap a WASM worker.
    This native re-entry is capped independently at a much lower, fixed depth, raising a catchable `RecursionError` once exceeded. So
    infinite `__repr__` recursion raises `RecursionError` (matching CPython's
    outcome, though not its exact depth), but a deep-but-finite chain that
    CPython's default 1000-frame limit would still render may raise
    `RecursionError` in Monty. The same cap applies to synchronous callback
    evaluation such as `list(map(f, xs))`, `list(filter(f, xs))`, `sorted()`/`list.sort(key=...)`,
    `min()`/`max(key=...)`, arithmetic and subscript dunders, and exotic `__init__` recursion.
    A chain of callable instances stored as class-level `__call__` members also has this cap;
    descriptor-mediated chains instead use the separate internal-frame cap, and
    ordinary Python-function `__call__` recursion uses the normal frame limit
    (see the "Recursion" section of [resource_limits.md](resource_limits.md)).
- **Comprehensions in the class body** can see class variables, because Monty
    inlines comprehensions into the enclosing scope. In CPython a comprehension
    has its own scope that skips the class scope, so only the *leftmost iterable*
    is evaluated in class scope and the body cannot see class variables
    (`[n + offset for n in nums]` referencing a class variable `offset` raises
    `NameError` in CPython but succeeds in Monty).
- **Same-name collision is rejected, not resolved.** When an enclosing-function
    local and a class variable share a name *and* a method or nested class
    captures the enclosing one (e.g. `def f(): x = 1; class Outer: x = 2; class Inner: y = x`),
    CPython keeps the two distinct (a class-dict entry vs. a closure cell).
    Monty maps one name to a single slot and so cannot represent both; it raises
    `NotImplementedError` at compile time ("class member 'x' that shadows a
    captured variable of the same name from an enclosing scope") rather than
    miscompiling. Distinct names work fine.

## Crossing the host boundary (`pydantic_monty` / `@pydantic/monty`)

A sandbox-defined class **instance** crosses out structurally: the host
receives a read-only `MontyClassProxy` with `.name`, `.is_dataclass`, `.id`
and `.attributes` (the instance `__dict__`, converted; the JS package spells
these `.name` / `.isDataclass` / `.id` / `.attributes`). The host cannot call
methods on it — the methods are defined only inside the sandbox, and the proxy holds
no live object. The instance and its class carry worker-generated uuids (stored
on the heap objects, so stable across crossings and dump/restore). Passing the
proxy back into the sandbox (as an input or an external-function result) hands
over the **original object** — `back is foo` and `isinstance(back, Foo)` hold —
with these divergences:

- The proxy's `attributes` are not applied on the way back: editing them
    host-side does not change the sandbox object (only a still-live sandbox
    object is resolved, and it keeps its own state).
- A proxy whose sandbox object has since been freed raises
    `RuntimeError: invalid input type: sandbox instance of 'Foo' (id ...) no longer exists` rather than materializing a
    host-backed copy.
- A proxy of a **host-sent** instance (produced after a restore) has no
    sandbox object to resolve to: passing it back re-enters as a host-backed
    copy built from its `attributes`, not the host's original object.

```python test="skip"
from pydantic_monty import Monty

with Monty() as pool, pool.checkout() as session:
    result = session.feed_run(
        'class A:\n    def __init__(self):\n        self.x = 1\nA()'
    )
    # result is MontyClassProxy(name='A', attributes={'x': 1})
```

Host-side `==` and `hash()` on a proxy follow the sandbox class only as far as
the host can replay it without running sandbox code.
A user-defined `__eq__` would need sandbox code, so the proxy compares by
identity instead, and its hash follows whatever `==` it ends up with:

- Each result builds its own proxy, so `a is b` is `False` across feeds.
    Proxies that compare by id still compare and hash equal when they stand
    for the same sandbox object.
- A proxy is a snapshot. Two proxies of the same dataclass object compare by
    their fields, so they are unequal when a field changed between the two
    results, or holds NaN; the sandbox's `self is other` makes them equal.
- A `@dataclass` (with the default `eq=True`) compares as its generated
    `__eq__` does: the same class (by uuid, so two classes sharing a name
    differ) with every field `==`. A frozen one hashes its fields; a non-frozen
    one without its own `__hash__` raises `TypeError: unhashable type: 'P'`
    from `hash()`, as in the sandbox.
- A field the instance never set (a body `__init__` that skips it) reads the
    class-level default in the sandbox. The host has no class defaults, so
    `==` and `hash()` raise `AttributeError` for it.
- A user-defined `__eq__`, in a plain class or a dataclass body, does not run
    on the host: proxies compare by identity, so two distinct objects the
    sandbox calls equal are unequal on the host, and a proxy never equals a
    non-proxy (`proxy == 5` is `False`). This also applies to a dataclass field
    holding such an instance.
- A user-defined `__hash__` does not run on the host either. Proxies hash by
    identity, except on a dataclass whose `__eq__` is generated: there they hash
    the fields `__eq__` compares (skipping unhashable values), so equal proxies
    hash equal.
- A dataclass proxy whose attributes hold a host object (a `ClassInstance`
    or `ClassType` the session still has), directly or inside a container,
    compares and hashes by identity: replaying its fields would run that
    object's own `__eq__` and `__hash__` on the host. The sandbox compares
    those fields.
- A class with `__eq__` and no `__hash__` stays unhashable. A frozen dataclass
    with a body `__eq__` hashes by identity, since its proxies compare by
    identity.
- Hashing a chain of proxies nested through their fields more than 1000 deep
    raises `RecursionError` on the host, even where the sandbox's own
    `__hash__` never recursed. A returned dict or set keyed by such a proxy
    fails to convert.
- For the sandbox's own answer, compare there:
    `session.feed_run('a == b', inputs={'a': p, 'b': q})`. This only works while
    both objects are still referenced in the sandbox.
- A proxy of a host-sent instance (after a restore) compares by identity: the
    host class's own `__eq__` is not recorded.
- A self-reference crosses as the placeholder string `'...'`, so two distinct
    self-referencing dataclass instances compare equal on the host, where the
    sandbox raises `RecursionError`.
- `attributes` returns a copy: editing it changes neither the proxy's `==` and
    hash nor the copy a restored session rebuilds from the proxy.

A sandbox-defined class **object** (`A` itself) still has no structural host
representation and converts to its type text (e.g. `"<class 'A'>"`). A user
`__repr__` is NOT consulted when an instance crosses the boundary — the host
gets the structured proxy, not the repr string.

## Host class instances (`ClassInstance` wrapper)

Host objects enter the sandbox only when explicitly wrapped in the host
package's `ClassInstance` policy wrapper (passing a bare dataclass or class
instance as an input raises `MontyConversionError` in Python, `TypeError` in
JS). Inside the sandbox they are proxies
whose eager attrs were copied at send time; everything else routes back to the
host by the wrapper's `id` uuid (never `id()` or any other address-derived
value). Divergences from real CPython objects:

- **`type(x)` returns a lightweight stand-in for the real class**, since the
    class itself stays on the host. The sandbox keeps one such object per host
    class id: `type(a) is type(b)` holds for instances of one class,
    `x.__class__` returns it, and a `ClassType` passed as a value with the same
    id resolves to it too (`type(p) is Point`); equality and hashing go by
    class id alone. It names the real class (`type(x).__name__` is `'Point'`,
    repr is `<class 'Point'>` — without CPython's module qualification like
    `<class 'mymod.Point'>`), and error messages name the real class too
    (`unhashable type: 'Point'`, `'Point' object is not subscriptable`) — always
    bare, so where CPython's message is module-qualified
    (`'mymod.Point' object does not support the context manager protocol (missed __exit__ method)`)
    Monty says `'Point'`. But it is not the class: calling it suspends
    a `__call__` request to the host, which only succeeds when the host granted
    `init` on a `ClassType` wrapper (see below); and — like Monty class objects
    generally — it exposes `__name__` and `__qualname__` (defaulting to `__name__`)
    plus any eager class attrs the host sent
    (when not supplied as eager attrs, `__module__`, `__doc__`, `__mro__`, `__bases__`, ... raise
    `AttributeError`, and so does `__class__`, which CPython answers with
    `type`). Returned to the host, it resolves back to the real class object
    when the class is registered in the session.
- **`isinstance(x, Point)` matches by exact class id only**: the host never
    sends bases, so an instance of a subclass is not an instance of `Point` in
    the sandbox, and `issubclass` does not exist.
- **`repr()` shows all eager attrs in order** (`Point(x=1, y=2)`). After
    sandbox code sets a new attribute, that attribute appears in the repr too —
    CPython's dataclass repr shows declared fields only.
- **Lazy attribute lookups consult the host for `obj.attr`, `getattr()` and
    `hasattr()`** — but not from inside a synchronous nested call the
    interpreter makes itself (a `__repr__`, `__eq__` or sort key invoked from
    Rust): there the lookup cannot suspend, so the attribute reads as absent
    (`hasattr` → `False`, `getattr` raises/returns the default). Underscore-
    prefixed names never consult the host (dunder probes stay local).
- **Lazy attribute reads run host code** (a `@property`, a JS getter, the
    wrapper's `convert_value`), and only a host `AttributeError` reads as
    "absent". Any other host exception is raised inside the sandbox where the
    read happened, and `hasattr()` / `getattr(obj, name, default)` do not
    swallow it (CPython treats a raising property the same way). A value the
    wire cannot carry raises `TypeError: Cannot convert X to Monty value ...`
    in the sandbox, where CPython would return it.
- **Lazy lookups are not cached**: every access is a fresh host round trip,
    and host-side mutations between accesses are visible. Eager attrs are a
    snapshot — host-side mutations after send are NOT visible, and sandbox
    `setattr` does not affect the host object.
- **`allowed_methods='all'` exposes only functions defined on the class**
    (its MRO is searched): a nested class, a callable stored as an attribute,
    or any other non-function class attribute raises `AttributeError` when
    called, where CPython would call it. An explicit set of names calls
    whatever `getattr` returns. In JS, `'all'` requires a function found on a
    prototype below `Object.prototype` / `Function.prototype`, so `toString()`,
    `hasOwnProperty()`, `call()`, `bind()` and the like are absent; and
    `constructor`, `__proto__`, `prototype`, `arguments` and `caller` are
    refused under every policy, an explicit list included.
- **Instances are not callable**: `x()` raises `TypeError: 'Point' object is not callable` under every wrapper policy,
    even if the class defines `__call__`.
    Only a host driving the protocol directly can answer the suspended `__call__` method call.
- **A method read as a value is not a bound method**: with the name only in
    `allowed_methods`, `m = x.greeting` raises `AttributeError` and
    `hasattr(x, 'greeting')` is `False` — only the call `x.greeting(...)`
    reaches the host. If the name is also in `lazy_attrs`, the read crosses as
    a host function proxy that is resolved by name through `external_lookup`
    when called, not bound to the instance.
- **Equality uses the eager attrs only** (same class + equal attrs);
    methods like a custom `__eq__` are not consulted. **Host instances are
    always unhashable** — matching CPython's rule for a class defining
    `__eq__` without `__hash__` — so a frozen dataclass that hashes in
    CPython raises `TypeError: unhashable type: '...'` in the sandbox.
- **Frozen dataclasses are not frozen in the sandbox**: there is no frozen
    policy on the wire, so in-sandbox `setattr` succeeds on the sandbox copy
    of any host instance (the host object is never touched).
- **`dataclasses.fields()` / `asdict()` do not work on host instances**;
    `dataclasses.is_dataclass(x)` returns the flag the host sent.
- Returning a host-sent instance gives the host the **original object**
    (identity preserved), discarding any sandbox-side attr mutations.
    The same wrapper sent twice *in one message* (two inputs of a feed, two arguments of a call, or nested twice in
    one value) is one sandbox object, so `a is b` holds.
    Each separate feed or call allocates its own proxy, so `a is b` across feeds is `False` even though the two are
    equal (same class uuid + attrs).
- **Instance ids are per wrapper; class ids are per process** (host
    classes) — Python keys class ids by `module.qualname` in
    `pydantic_monty.class_instance.type_id_cache`, JS by class object — so
    instances of the same host class compare equal by type across sessions in
    one process. In a fresh process the ids differ unless pinned explicitly
    (`ClassType(..., id=...)`, or pre-seeding the cache) — required when
    restoring a dump there. Because the Python key is the name, two distinct
    class objects sharing a `module.qualname` (a class redefined in a notebook
    cell, or built by a factory function) get the same default id, and sending
    both into one session raises `ValueError` rather than silently aliasing
    them — give one an explicit `id`. JS validates an explicit `id` as a
    canonical uuid and stores it lowercased, so `wrapper.id` may differ in case
    from the value passed. Sandbox-defined uuids live in the heap and survive
    dump/restore.
- **Inheritance is not modelled**: a host class's bases are not sent, so
    base-class attributes and methods are not consulted, and `__bases__`
    raises `AttributeError`.
- **The host keeps every wrapper it sends until the session ends**: each
    wrapper sent (nested ones included), each `init=True` construction and each
    `convert_value` wrap adds an entry to the host-side instance store that
    `max_memory` does not count; re-sending a wrapper with the same id
    overwrites its entry rather than adding one, with the last wrapper's policy winning.
    Wrappers registered before a conversion failure remain retained too.
    There is no entry cap; bound the objects exposed or recycle long-lived sessions.

## Host classes (`ClassType` wrapper)

A host may pass a bare *class* into the sandbox with the `ClassType` policy
wrapper — `ClassInstance`'s sibling, applied to the class object itself:
`eager_attrs` sends class constants with the type, `lazy_attrs` serves them
on demand, and `allowed_methods` exposes classmethods/staticmethods (calls
and lazy lookups route to the host by the class uuid, exactly like instance
routing). With `init=True` (`pydantic_monty.ClassType(Point, init=True)`; JS
`new ClassType(Point, { init: true })`) sandbox code can also call the
class; the construction crosses as a `__call__` method call, runs
**host-side**, and the constructed instance crosses back wrapped with the
wrapper's `instance_*` policies (`instance_eager_attrs`, `instance_lazy_attrs`,
`instance_allowed_methods`; JS `instanceEagerAttrs`, ...). `init` is purely
host-side policy — it never crosses the wire, and the wrapper checks it on
every construction request. Divergences:

- Missing/denied class attributes raise CPython's type-object wording
    (`AttributeError: type object 'Point' has no attribute 'x'`). Like
    instance attrs, only `Type.attr` syntax consults the host, underscore
    names stay local, and lazy class lookups are not cached.
- **`allowed_methods` on a `ClassType` exposes classmethods and
    staticmethods only**, under `'all'` and an explicit set alike: calling an
    instance method through the class (`Person.greet(other)`) raises
    `AttributeError: type object 'Person' has no attribute 'greet'`, where
    CPython would pass `other` as `self`. In JS, `'all'` exposes the class's
    own static functions, none inherited from a base class.
- With `init` absent or false, calling the class raises
    `TypeError: cannot instantiate host class 'Point'` (CPython would
    construct). That includes `type(x)()` on a plain `ClassInstance`: sending
    an instance registers a default `ClassType` for its class, with `init`
    false.
- Constructor exceptions propagate into the sandbox like external-function
    errors.
- After a session restore the class registration is gone: construction and
    classmethod calls raise `RuntimeError`, lazy class attrs raise
    `AttributeError`, and a host class crossing back to the host (as a value,
    or as `type(x)`) is a read-only `MontyClassTypeProxy` (`name`, `id`,
    `is_dataclass`, `attributes`) rather than the original class; passing the
    proxy back in re-enters as the same sandbox type object. In JS an
    unregistered class comes back as a plain `{__monty_type__: 'Type', ...}`
    marker; a registered one resolves to the class object.
- JS constructors have no keyword arguments; kwargs arrive as a trailing
    options-bag argument, as with wrapped method calls, and a `__proto__`
    keyword is dropped from that bag.
- Eager class attrs are a snapshot at send time, and (like eager instance
    attrs) host-side mutations after send are not visible. They are re-sent on
    every crossing of the class and of each of its instances (the cost scales
    with the number of eager class attrs): a non-empty set replaces the
    sandbox copy, an empty set leaves it alone, so re-sending cannot clear it;
    a re-send also overwrites the class name and `is_dataclass` flag.
- Dumps written before the shared-type-object layout (dump format version 8)
    are rejected on load.

## What does NOT exist for user code

- Subclassing native types and exceptions (see "Inheritance" above).
- Metaclasses and any other metaclass-driven namespace
    customization.
- `__slots__`.
- Abstract base classes (`abc.ABC`, `@abstractmethod`).
- **Classes are barely introspectable**: `__dict__` and `dir()` are
    unavailable (`cls.__name__`, `cls.__qualname__`, `cls.__module__`, `cls.__doc__` and `cls.__annotations__` work, see
    [typing.md](typing.md#annotations)). A class decorator can therefore
    inspect those attributes and annotated fields, but cannot enumerate the class namespace.
- **Tracebacks from decorator application point at the whole `class` statement**
    (a span from the first decorator through the body, with the body elided as
    `...<N lines>...`), where CPython pins the individual decorator that raised.
    Every decorator in a stack reports that same location; only the callee frame
    identifies which one raised.
- Dunder protocols not dispatched for user-defined instances include `__new__`, `__ne__`, ordering comparisons,
    `__complex__`, `__format__`, and all in-place arithmetic dunders (`__iadd__`, etc.).
    Augmented assignment falls back to binary arithmetic rather than calling an in-place dunder,
    except `@=`, which is rejected at compile time.
    `__ne__` is always the negation of `__eq__`, so a custom `__ne__` is ignored.
- **Returning `bool` from `__int__` or `__index__` does not emit a `DeprecationWarning`.**
- **Subscript assignment does not dispatch `__index__`.** `lst[obj] = x` raises
    `TypeError: list indices must be integers or slices, not Foo` where CPython
    coerces and assigns; only the read side takes the index path.
- **`slice()` stores coerced bounds, not the objects passed.** CPython's
    `slice()` keeps its arguments untouched and only calls `__index__` when the
    slice is *used*, so `slice(obj).start` is `obj`; Monty coerces during
    construction, so it is the resulting `int`. A bound whose `__index__` raises
    therefore raises at `slice(...)` rather than at use, and one that is neither
    `None`, an `int`, nor `__index__`-able is rejected up front instead of on
    first use.
- **Slice bounds are stored saturated to `i64`.** Because bounds are coerced at
    construction (above), one beyond `i64` is clamped to `i64::MIN`/`i64::MAX`
    rather than kept exact: `slice(10**30).stop` is `9223372036854775807`, where
    CPython reports `10**30`. *Slicing* with such a bound still matches CPython —
    it clamps to the sequence either way, so `[1, 2, 3][10**30:]` is `[]` — the
    divergence is only visible by reading the attribute back. This applies to
    bounds written as literals and to those returned by `__index__` alike. Plain
    indexing is unaffected: `[1, 2, 3][10**30]` raises `IndexError` as CPython
    does.
- `__contains__` cannot suspend on an external or OS call; it raises `NotImplementedError` inside the method.
    `__iter__` and `__next__` have the same restriction in collection constructors and synchronous native iterator
    adaptors, but not in `for`, comprehensions, direct `iter()`/`next()`, or `functools.reduce()` calls.
    See [iter.md](iter.md) for other iteration restrictions.
    Two related protocols are still not dispatched:
    - the legacy `__getitem__`-only fallback: CPython iterates a class defining
        `__getitem__` but not `__iter__` from index 0 until `IndexError`, while
        Monty reports it as not iterable. (`monty -t` accepts `iter(obj)` for
        such a class, so this fails only at runtime, see [iter.md](iter.md).)
    - `__reversed__`, so `reversed(obj)` on any user instance raises
        `TypeError: '{cls}' object is not reversible`. That matches CPython for a
        class defining neither `__reversed__` nor `__len__` + `__getitem__`, and
        diverges for one that does.
- `__next__` is looked up on the class only, never the instance `__dict__`.
- Attribute-access hooks are **never** dispatched: `__getattr__`,
    `__getattribute__`, `__setattr__`, `__delattr__`, and `__del__`. A missing
    attribute always raises the default `AttributeError` even when the class
    defines `__getattr__`, and attribute writes always go straight to the
    instance `__dict__`. The one exception is the `__setattr__` that
    `@dataclass(frozen=True)` generates, which assignment honours (see
    [dataclasses.md](dataclasses.md)).
    `object.__setattr__` exists (see below) and, since there are no hooks to skip, differs from a plain `obj.x = v` only on a
    `@dataclass(frozen=True)` instance, which it writes to and `obj.x = v`
    refuses — the same escape hatch CPython's generated `__init__` uses. On a
    class object it does not write at all, where `Foo.x = v` sets a class member.
- Introspection attributes other than `__name__`, `__qualname__`, `__module__`, `__doc__`, `__annotations__`
    and `obj.__class__`: `Foo.__dict__`, `obj.__dict__`,
    `Foo.__annotate__` of a compiled class
    (a `type()` namespace may bind its own; see [typing.md](typing.md#annotations)), and explicit
    `obj.__repr__()` / `obj.__str__()` calls when the class defines none, all
    raise `AttributeError`.
- Class-body statements other than a `def`, a nested `class`, a simple
    `name [: T] = <expr>` variable assignment, `del`, `pass`, `...`, or a docstring,
    e.g. `if`/`for`/`while` in the class body, or tuple/multiple assignment
    targets (rejected at parse time).
- Assignment expressions (`:=`) that bind in the class-body scope: in
    class-variable values, method parameter defaults, lambda parameter
    defaults, and a nested class's decorators, base classes, or keyword
    arguments (rejected at parse time). In CPython the walrus target becomes a
    class member (`class C: x = (y := 5)` gives `C.y`); Monty's class-namespace
    assembly only records directly-assigned names, so the syntax is reserved
    rather than silently dropping the binding. A walrus inside a lambda *body*
    (`f = lambda: (z := 1)`) or a nested class's method body binds in that
    inner scope and works. A walrus in a comprehension in the class body is also
    rejected (CPython rejects that too, but as a `SyntaxError` with different
    wording).
- **Implicit class attributes are not all bound during the class body.** For example, `del __module__` raises
    `NameError`, where CPython deletes the binding.

## `object`

`object` is the root of every class (see [Inheritance](#inheritance)).

- **Only some members resolve.** `__init__`, `__new__`, `__init_subclass__`, `__setattr__`, `__name__`,
    `__qualname__`, `__module__`, `__doc__` (always `None`, as on all native types),
    `__bases__`, `__mro__` and `mro()` work; the rest of what CPython's `object` carries (`__eq__`,
    `__getattribute__`, `__dict__`, ...) raises
    `AttributeError: type object 'object' has no attribute '...'`.
- **`object.__setattr__` accepts only instances of sandbox-defined classes.**
    Anything else raises CPython's
    `AttributeError: '<type>' object has no attribute '<name>' and no __dict__ for setting new attributes` — including
    a class object, where CPython instead raises `TypeError: can't apply this __setattr__ to type object`.
- **It reprs as `<built-in function object.__setattr__>`**, where CPython says
    `<slot wrapper '__setattr__' of 'object' objects>`.

## `FrozenInstanceError`

Raised when assigning to a field of a dataclass declared in the sandbox with
`@dataclass(frozen=True)`, or by calling its generated `__delattr__` directly
(see [dataclasses.md](dataclasses.md)); host-supplied instances
are never frozen in the sandbox (see "Host class instances" above). Subclass
of `AttributeError`, so `except AttributeError:` catches it, as in CPython's
`dataclasses` module. A plain `class` is never frozen, and
`object.__setattr__` writes past the check either way.

## Descriptor limitations

- Direct calls (`obj.attr(...)`) evaluate arguments before descriptor binding.
    Read the attribute into a variable first when binding order matters.
- `property` does not infer `__doc__` from its getter; pass `doc=` explicitly.
    `__doc__` and `__name__` cannot be reassigned on the property object.
- `classmethod` and `staticmethod` expose `__func__`, `__wrapped__`, and `__name__`, but do not copy
    other function metadata (including `__doc__`) or expose a writable wrapper `__dict__`.
- Descriptor types cannot be subclassed, since sandbox classes can only inherit from other sandbox classes and `object`.
- Native operations that already run Python hooks synchronously, including dataclass comparison and repr,
    also require descriptor reads to finish synchronously.
    Data-descriptor setters in the synthesized dataclass initializer also cannot suspend; see [dataclasses.md](dataclasses.md).
- Explicit `property.__get__` and other methods on the descriptor *type* are unavailable;
    access the methods on the descriptor object instead (`descriptor.__get__(obj, cls)`).
