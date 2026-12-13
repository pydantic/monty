"""Drive the child-scope library one command at a time for live heap checks."""
# ruff: noqa: F821


def step(task='T0'):
    """Choose one task; never auto-drain runnable work."""
    command(state, {'run': 'R7', 'kind': 'advance', 'task': task})


def settle(task, value=None, outcome='value'):
    """Queue an owning value or error at the selected operation."""
    wait = state['tasks'][task]['wait']
    command(
        state,
        {'run': 'R7', 'kind': 'settle', 'task': task, 'boundary': wait['boundary'], 'outcome': outcome, 'value': value},
    )


def cancel(task='T0'):
    """Latch scope intent independently of an operation reply."""
    command(
        state,
        {
            'run': 'R7',
            'kind': 'cancel',
            'task': task,
            'scope': state['tasks'][task]['scope'],
            'reason': 'counted-cancel',
        },
    )


def park_children():
    """Park both child frames with shared handle aliases."""
    step()
    step()
    step()
    step('T1')
    settle('T1', token)
    step('T1')
    step('T2')
    settle('T2', token)
    step('T2')


def finish_child(task):
    """Close a body, yield and settle its deferred release, then exit."""
    step(task)
    step(task)
    settle(task)
    step(task)
