"""Extract bytearray unittest methods from the pinned CPython test sources."""

import ast
from io import StringIO


def class_methods(source: str, name: str, members: str) -> str:
    cls = next(node for node in ast.parse(source).body if isinstance(node, ast.ClassDef) and node.name == name)
    lines = StringIO(source, newline='').readlines()
    methods = {node.name: node for node in cls.body if isinstance(node, ast.FunctionDef)}
    parts = []
    for member in members.split():
        node = methods[member]
        if node.decorator_list:
            raise ValueError(f'{name}.{member} requires its upstream decorators')
        parts.extend(lines[node.lineno - 1 : node.end_lineno])
        parts.append('\n')
    return ''.join(parts)


def bytearray_suite(bytes_source: str, strings_source: str) -> str:
    """Keep the upstream method bodies, without importing CPython's C test modules."""
    parts = ['import re\nimport sys\nimport unittest\n\nif sys.maxsize < 2**32:\n    import struct\n\n']

    def definition(source: str, name: str, header: str, members: str) -> None:
        parts.extend(('\n', header, '\n', class_methods(source, name, members)))

    definition(bytes_source, 'Indexable', 'class Indexable:', '__init__ __index__')
    definition(
        bytes_source,
        'BaseBytesTest',
        'class BaseBytesTest:',
        """
        assertTypedEqual test_basics test_empty_sequence test_from_iterable test_from_tuple test_from_list
        test_from_index test_from_ssize test_constructor_type_errors test_constructor_value_errors
        test_constructor_exceptions test_compare test_reversed test_getslice test_extended_getslice test_encoding
        test_decode test_from_int test_concat test_repeat_1char test_contains test_hex test_join
        test_hex_separator_basics test_hex_separator_five_bytes test_hex_separator_six_bytes test_count
        test_startswith test_endswith test_find test_rfind test_index test_rindex test_imod test_rmod test_replace
        test_replace_int_error test_split_string_error test_split_int_error test_split_unicodewhitespace
        test_rsplit_unicodewhitespace test_partition test_rpartition test_partition_string_error
        test_partition_int_error test_strip_string_error test_strip_int_error test_center test_ljust test_rjust
        test_xjust_int_error test_ord test_maketrans test_none_arguments test_integer_arguments_out_of_byte_range
        test_find_etc_raise_correct_error_messages test_translate
        """,
    )
    definition(
        bytes_source,
        'ByteArrayTest',
        'class ByteArrayTest(BaseBytesTest, unittest.TestCase):\n    type2test = bytearray',
        """
        test_getitem_error test_setitem_error test_nohash test_reverse test_clear test_copy test_regexps
        test_setitem test_delitem test_setslice test_setslice_extend test_extended_set_del_slice test_setslice_trap
        test_iconcat test_irepeat test_irepeat_1char test_extend test_remove test_pop test_nosort test_append
        test_insert test_copied test_resize test_partition_bytearray_doesnt_share_nullstring test_iterator_length_hint
        """,
    )
    definition(
        bytes_source,
        'BytearrayPEP3137Test',
        'class BytearrayPEP3137Test(unittest.TestCase):',
        'marshal test_returns_new_copy',
    )
    definition(
        bytes_source,
        'AssortedBytesTest',
        'class AssortedBytesTest(unittest.TestCase):',
        """
        test_compare_bytes_to_bytearray test_literal test_return_self
        """,
    )
    definition(strings_source, 'Sequence', 'class Sequence:', '__init__ __len__ __getitem__')
    definition(
        strings_source,
        'BaseTest',
        'class BaseTest:',
        """
        fixtype checkequal checkraises checkcall _get_teststrings _assert_cmp test_fixtype test_add test_mul
        test_cmp test_count test_count_keyword test_find test_rfind test_index test_rindex test_find_many_lengths
        test_find_with_memory test_replace_uses_two_way_maxcount test_lower test_upper test_expandtabs test_split
        test_rsplit test_replace test_removeprefix test_removesuffix test_capitalize test_additional_split
        test_additional_rsplit test_strip_whitespace test_strip test_ljust test_rjust test_center test_swapcase
        test_zfill test_islower test_isupper test_istitle test_isspace test_isalpha test_isalnum test_isascii
        test_isdigit test_title test_splitlines
        """,
    )
    definition(
        bytes_source, 'FixedStringTest', 'class FixedStringTest(BaseTest):\n    contains_bytes = True', 'fixtype'
    )
    parts.append('class ByteArrayAsStringTest(FixedStringTest, unittest.TestCase):\n    type2test = bytearray\n')
    return ''.join(parts)
