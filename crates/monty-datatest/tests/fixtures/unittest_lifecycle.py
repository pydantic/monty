"""Run the mounted unittest through its success, failure, and cleanup paths."""

from unittest import TestCase, TestResult, expectedFailure, skip
from unittest.suite import BaseTestSuite

events: list[str] = []


class BrokenSetup(TestCase):
    def setUp(self):
        self.addCleanup(events.append, 'cleanup after setup')
        raise ValueError('setup')

    def test_body(self):
        events.append('unexpected body')

    def tearDown(self):
        events.append('unexpected teardown')


result = BrokenSetup('test_body').run()
assert result.testsRun == 1
assert events == ['cleanup after setup']
assert [message.splitlines()[-1] for _, message in result.errors] == ['ValueError: setup']
assert result.failures == []


class BrokenTest(TestCase):
    def test_body(self):
        self.addCleanup(self.broken_cleanup, 'first cleanup')
        self.addCleanup(self.broken_cleanup, 'second cleanup')
        self.fail('body')

    def tearDown(self):
        events.append('teardown')
        raise ValueError('teardown')

    def broken_cleanup(self, name: str):
        events.append(name)
        raise ValueError(name)


class Passing(TestCase):
    def test_body(self):
        events.append('passed')


result = TestResult()
result.failfast = True
BaseTestSuite([BrokenTest('test_body'), Passing('test_body')]).run(result)
assert result.testsRun == 1
assert events == ['cleanup after setup', 'teardown', 'second cleanup', 'first cleanup']
assert [message.splitlines()[-1] for _, message in result.failures] == ['AssertionError: body']
assert [message.splitlines()[-1] for _, message in result.errors] == [
    'ValueError: teardown',
    'ValueError: second cleanup',
    'ValueError: first cleanup',
]
assert result.wasSuccessful() is False


class Skips(TestCase):
    @skip('decorator')
    def test_decorated(self):
        self.fail('ran a skipped test')

    def test_dynamic(self):
        self.addCleanup(events.append, 'cleanup after skip')
        self.skipTest('runtime')


result = BaseTestSuite([Skips('test_decorated'), Skips('test_dynamic')]).run(TestResult())
assert result.testsRun == 2
assert [why for _, why in result.skipped] == ['decorator', 'runtime']
assert events[-1] == 'cleanup after skip'
assert result.wasSuccessful() is True


class ExpectedFailures(TestCase):
    @expectedFailure
    def test_expected(self):
        with self.subTest(i=1):
            self.fail('expected')
        events.append('unexpected continuation')

    @expectedFailure
    def test_unexpected(self):
        pass


result = BaseTestSuite([ExpectedFailures('test_expected'), ExpectedFailures('test_unexpected')]).run(TestResult())
assert [message.splitlines()[-1] for _, message in result.expectedFailures] == ['AssertionError: expected']
assert [case.id().rsplit('.', 1)[-1] for case in result.unexpectedSuccesses] == ['test_unexpected']
assert 'unexpected continuation' not in events, 'an expected subtest failure should stop the enclosing test'
assert result.wasSuccessful() is False


class Subtests(TestCase):
    def test_nested(self):
        self.addCleanup(events.append, 'cleanup after subtests')
        with self.subTest(i=1, j=2):
            with self.subTest(i=3):
                self.fail('nested')
        events.append('after subtests')


for failfast in (False, True):
    events.clear()
    result = TestResult()
    result.failfast = failfast
    Subtests('test_nested').run(result)
    [(case, message)] = result.failures
    assert case.id().endswith('.Subtests.test_nested (i=3, j=2)') is True
    assert message.splitlines()[-1] == 'AssertionError: nested'
    assert events == (['cleanup after subtests'] if failfast else ['after subtests', 'cleanup after subtests'])
