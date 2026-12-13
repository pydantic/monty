"""Helpers for native before-teardown ownership checks of the actual library."""
# ruff: noqa: F821


def step(task='T0'):
    command(state, {'run': 'R11', 'kind': 'advance', 'task': task})


def settle(task='T0', value=None, outcome='value'):
    command(
        state,
        {
            'run': 'R11',
            'kind': 'settle',
            'task': task,
            'boundary': state['tasks'][task]['wait']['boundary'],
            'outcome': outcome,
            'value': value,
        },
    )


def cancel(reason='alarm'):
    command(state, {'run': 'R11', 'kind': 'cancel', 'task': 'T0', 'scope': 'S0', 'reason': reason})


def park_children():
    step()
    step()
    step()
    for task in ['T1', 'T2']:
        step(task)
        settle(task, token)
        step(task)


def finish_child(task):
    step(task)
    step(task)
    settle(task)
    step(task)
    settle(task)
    step(task)
