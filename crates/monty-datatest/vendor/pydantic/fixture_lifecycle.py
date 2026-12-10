"""Fixture-engine contract run separately from the upstream inventory, including deliberate failures."""

import pytest

trace = []


@pytest.fixture(scope='module', params=['a', 'b'], ids=['first', 'second'])
def seed(request):
    trace.append(f'seed {request.param}')
    return request.param


@pytest.fixture(scope='module', name='shared')
def shared_resource(seed):
    trace.append(f'module setup {seed}')
    yield []
    trace.append(f'module teardown {seed}')


@pytest.fixture(autouse=True)
def child(shared, request):
    trace.append('child setup')
    request.addfinalizer(lambda: trace.append('child finalizer'))
    yield shared
    trace.append('child teardown')


@pytest.fixture
def broken_setup(child, request):
    trace.append('broken setup')
    request.addfinalizer(lambda: trace.append('partial setup cleanup'))
    raise ValueError('fixture setup failed')


@pytest.fixture
def broken_teardown(child):
    yield child
    trace.append('broken teardown')
    raise ValueError('fixture teardown failed')


@pytest.mark.parametrize('value', [pytest.param(1, id='one'), pytest.param(2, id='two')])
def test_shared(shared, child, value):
    assert child is shared
    child.append(value)
    trace.append(f'first body {value}')


def test_body_failure(shared):
    assert shared == [1, 2]
    trace.append('second body')
    raise ValueError('test body failed')


def test_setup_failure(broken_setup):
    raise AssertionError('body ran after setup failure')


def test_teardown_failure(broken_teardown):
    assert broken_teardown == [1, 2]
    trace.append('last body')


_monty_test_names = [name for name in locals() if name.startswith('test_')]
