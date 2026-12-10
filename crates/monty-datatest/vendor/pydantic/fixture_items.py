"""Module and function nodes for pytest's fixture engine, without filesystem or plugin discovery."""

from itertools import product

import pytest
from _pytest.fixtures import FixtureDef, FixtureFunctionDefinition, TopRequest
from _pytest.runner import SetupState


class Node:
    """A scope whose finalizers belong to pytest's SetupState stack."""

    def __init__(self, state):
        self.state = state

    def addfinalizer(self, finalizer):
        self.state.addfinalizer(finalizer, self)

    def setup(self):
        pass

    def teardown(self):
        pass


class Item(Node):
    """Supply the function item attributes used by TopRequest and SetupState."""

    def __init__(self, parent, nodeid, function, spec, definitions, kwargs, indices):
        super().__init__(parent.state)
        self.parent = parent
        self.nodeid = nodeid
        self.function = function
        self.fixturenames = spec['fixtures']
        self.arguments = spec['arguments']
        self.funcargs = kwargs
        self.indices = indices
        self.request = TopRequest(self, {name: [definitions[name]] for name in self.fixturenames if name != 'request'})

    def listchain(self):
        return [self.parent, self]

    def setup(self):
        self.request._fillfixtures()

    def run(self):
        self.function(**{name: self.funcargs[name] for name in self.arguments})


def module_items(state, module, filename, plan):
    """Use reference signatures, but expand rows and bind fixture factories inside Monty."""
    parent = Node(state)
    definitions = {}
    for name, factory in plan['fixtures'].items():
        wrapper = getattr(module, factory['binding'])
        assert isinstance(wrapper, FixtureFunctionDefinition), name
        marker = wrapper._fixture_function_marker
        assert (wrapper.name, marker.scope, marker.autouse) == (name, factory['scope'], factory['autouse'])
        definitions[name] = FixtureDef(wrapper, factory['arguments'], factory['generator'])
    items = []
    for name in module._monty_test_names:
        function = getattr(module, name)
        spec = plan['tests'][name]
        nodeid = f'{filename}::{name}'
        axes = spec['axes']
        assert (None in axes) == (function in pytest.mark.cases), nodeid
        assert {axis for axis in axes if axis is not None} == {
            name for name in spec['fixtures'] if name != 'request' and definitions[name].params is not None
        }
        names, rows = pytest.mark.cases.get(function, ((), ()))
        sizes = [len(rows) if axis is None else len(definitions[axis].params) for axis in axes]
        for indices in product(*(range(size) for size in sizes)):
            ids, kwargs, params = [], {}, {}
            for axis, index in zip(axes, indices):
                if axis is None:
                    row = rows[index]
                    assert row.id is not None, nodeid
                    ids.append(row.id)
                    kwargs = dict(zip(names, row.values))
                else:
                    ids.append(definitions[axis].ids[index])
                    params[axis] = index
            case = f'{nodeid}[{"-".join(ids)}]' if axes else nodeid
            items.append(Item(parent, case, function, spec, definitions, kwargs, params))
    return items


def run_modules(modules, plans, order, *, report=True):
    """Finish every scope even after a setup or test failure. A teardown error fails the item."""
    state = SetupState()
    items = []
    for filename, module in modules.items():
        items.extend(module_items(state, module, filename, plans[filename]))
    by_id = {item.nodeid: item for item in items}
    assert len(by_id) == len(items), 'duplicate sandbox case IDs'
    assert len(set(order)) == len(order), 'duplicate reference case IDs'
    missing = set(order) - set(by_id)
    unexpected = set(by_id) - set(order)
    assert not (missing or unexpected), (missing, unexpected)
    # Pytest groups higher-scoped parameters across test functions to minimize fixture restarts.
    items = [by_id[nodeid] for nodeid in order]
    passed = []
    failed = []
    for index, item in enumerate(items):
        nextitem = items[index + 1] if index + 1 < len(items) else None
        phase = 'setup'
        before = len(failed)
        try:
            state.setup(item)
            phase = 'call'
            item.run()
        except BaseException as exc:
            failed.append([item.nodeid, phase, type(exc).__name__, str(exc)])
        finally:
            try:
                state.teardown_exact(nextitem)
            except BaseException as exc:
                failed.append([item.nodeid, 'teardown', type(exc).__name__, str(exc)])
        if len(failed) == before:
            passed.append(item.nodeid)
            if report:
                print(f'PASS {item.nodeid}')
    if report:
        for nodeid, phase, error, reason in failed:
            print(f'FAIL {nodeid} ({phase}): {error}: {reason}')
    return passed, failed
