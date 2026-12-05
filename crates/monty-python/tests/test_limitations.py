"""Known CPython divergences must be recorded in the matching limitations page."""

from __future__ import annotations

from pathlib import Path

from conftest import RunMonty
from inline_snapshot import snapshot

LIMITATIONS_DIR = Path(__file__).resolve().parents[3] / 'docs' / 'limitations'


def test_custom_host_exception_subclass_is_flattened_and_documented(monty_run: RunMonty):
    """A host `ValueError` subclass reaches the sandbox as `ValueError`, and the
    limitations page must say so rather than pointing users at host subclasses."""

    class LedgerError(ValueError):
        pass

    def debit() -> None:
        raise LedgerError('overdrawn')

    result = monty_run(
        """
try:
    debit()
except Exception as e:
    result = type(e).__name__, str(e)
result
""",
        external_lookup={'debit': debit},
    )
    assert result == snapshot(('ValueError', 'overdrawn'))

    text = (LIMITATIONS_DIR / 'exceptions.md').read_text(encoding='utf-8')
    assert 'subclasses an implemented exception' in text
