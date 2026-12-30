import copy
import pickle
import platform
import sys

import pytest

from cbor2 import CBORSimpleValue, CBORTag, loads, undefined

if sys.version_info < (3, 15):
    from cbor2 import frozendict


class TestUndefined:
    def test_bool(self) -> None:
        assert not undefined

    def test_repr(self) -> None:
        assert repr(undefined) == "undefined"

    @pytest.mark.skipif(
        platform.python_implementation() == "PyPy", reason="PyPy does not raise TypeError"
    )
    def test_singleton(self) -> None:
        with pytest.raises(TypeError, match="cannot create 'cbor2.UndefinedType' instances"):
            type(undefined)()


class TestCBORTag:
    def test_bad_args(self) -> None:
        with pytest.raises(TypeError):
            CBORTag("foo", "bar")  # type: ignore[arg-type]

    def test_attr(self) -> None:
        tag = CBORTag(1, "foo")
        assert tag.tag == 1
        assert tag.value == "foo"

    def test_compare(self) -> None:
        tag1 = CBORTag(1, "foo")
        tag2 = CBORTag(1, "foo")
        tag3 = CBORTag(2, "bar")
        tag4 = CBORTag(2, "baz")
        assert tag1 is not tag2
        assert tag1 == tag2
        assert not (tag1 == tag3)
        assert tag1 != tag3
        assert tag3 >= tag2
        assert tag3 > tag2
        assert tag2 < tag3
        assert tag2 <= tag3
        assert tag4 >= tag3
        assert tag4 > tag3
        assert tag3 < tag4
        assert tag3 <= tag4

    def test_compare_unimplemented(self) -> None:
        tag = CBORTag(1, "foo")
        assert not tag == (1, "foo")
        with pytest.raises(TypeError):
            tag <= (1, "foo")

    def test_recursive_repr(self) -> None:
        some_list: list[CBORTag] = []
        tag = CBORTag(1, some_list)
        some_list.append(tag)
        assert repr(tag) == "CBORTag(1, [...])"

    def test_self_referential_hash(self) -> None:
        # Payload for 28(999(29(0))), whose value turns out to be the tag itself.
        # Without the hash guard this crashes the interpreter on Python 3.12-3.13
        # (GHSA-6rgc-8hxm-rj7p)
        tag = loads(b"\xd8\x1c\xd9\x03\xe7\xd8\x1d\x00")
        assert tag.value is tag
        with pytest.raises(RuntimeError, match="not hashable") as excinfo:
            hash(tag)

        assert "contains a reference to itself" in str(excinfo.value.__cause__)

    def test_self_referential_eq(self) -> None:
        # Without the comparison guard, comparing cyclic tags crashes the
        # interpreter on some builds (observed as a segfault on Python 3.12)
        tag = loads(b"\xd8\x1c\xd9\x03\xe7\xd8\x1d\x00")
        # Identity fast path (intentional self-comparison)
        assert tag == tag  # noqa: PLR0124
        # Comparisons that terminate on the shared reference are allowed
        assert tag == CBORTag(999, tag)
        with pytest.raises(RuntimeError, match="contains a reference to itself"):
            tag == CBORTag(999, CBORTag(999, tag))

    def test_self_referential_repr(self) -> None:
        # Without the repr guard, printing cyclic tags crashes the interpreter on
        # some builds (observed as a segfault on Python 3.12)
        tag = loads(b"\xd8\x1c\xd9\x03\xe7\xd8\x1d\x00")
        assert repr(tag) == "CBORTag(999, ...)"

    def test_non_hashable(self) -> None:
        with pytest.raises(RuntimeError, match="This CBORTag is not hashable"):
            hash(CBORTag(1, []))

    def test_repr(self) -> None:
        assert repr(CBORTag(600, "blah")) == "CBORTag(600, 'blah')"


class TestCBORSimpleValue:
    def test_equals(self) -> None:
        tag1 = CBORSimpleValue(1)
        tag2 = CBORSimpleValue(1)
        tag3 = CBORSimpleValue(21)
        tag4 = CBORSimpleValue(99)
        assert tag1 == tag2
        assert tag1 == 1
        assert not tag2 == "21"
        assert tag1 != tag3
        assert tag1 != 21
        assert tag2 != "21"
        assert tag4 > tag1
        assert tag4 >= tag3
        assert 99 <= tag4
        assert 100 > tag4
        assert tag4 <= 100
        assert 2 < tag4
        assert tag4 >= 99
        assert tag1 <= tag4

    def test_ordering(self) -> None:
        randints = [9, 7, 3, 8, 4, 0, 2, 5, 6, 1]
        expected = [CBORSimpleValue(v) for v in range(10)]
        disordered = [CBORSimpleValue(v) for v in randints]
        assert expected == sorted(disordered)
        assert expected == sorted(randints)

    @pytest.mark.parametrize("value", [-1, 24, 31, 256])
    def test_simple_value_out_of_range(self, value: int) -> None:
        with pytest.raises(ValueError, match="simple value out of range"):
            CBORSimpleValue(value)

    def test_repr(self) -> None:
        assert repr(CBORSimpleValue(1)) == "CBORSimpleValue(1)"

    def test_hash_matches_int(self) -> None:
        # CBORSimpleValue(n) compares equal to the int n, so it must also hash like n,
        # otherwise the two are not interchangeable as mapping keys or set members
        assert hash(CBORSimpleValue(5)) == hash(5)
        mapping: dict[int | CBORSimpleValue, str] = {5: "x"}
        assert mapping[CBORSimpleValue(5)] == "x"
        mapping = {CBORSimpleValue(5): "x"}
        assert mapping[5] == "x"
        assert len({5, CBORSimpleValue(5)}) == 1


class TestFrozendict:
    def test_from_dict(self) -> None:
        d: dict[int | str, int | str] = {1: 2, "foo": "bar"}
        obj = frozendict[int | str, int | str](d)
        assert obj[1] == 2
        assert obj["foo"] == "bar"
        assert obj == d

    def test_from_kwargs(self) -> None:
        obj = frozendict[str, str | int](foo="bar", xyz=123)
        assert obj["foo"] == "bar"
        assert obj["xyz"] == 123

    def test_immutable(self) -> None:
        d: dict[int | str, int | str] = {1: 2, "foo": "bar"}
        obj = frozendict[int | str, int | str](d)
        obj_hash = hash(obj)

        d[1] = 3
        assert obj[1] == 2
        assert hash(obj) == obj_hash

    def test_hash_depends_on_pairing(self) -> None:
        obj1 = frozendict[int, int]({1: 1, 2: 2})
        obj2 = frozendict[int, int]({1: 2, 2: 1})
        assert obj1 != obj2
        assert hash(obj1) != hash(obj2)
        assert hash(obj1) == hash(frozendict[int, int]({2: 2, 1: 1}))

    def test_items(self) -> None:
        obj = frozendict[int, int]({1: 2, 3: 4})
        items = obj.items()
        assert len(items) == 2
        assert list(items) == [(1, 2), (3, 4)]

    def test_keys(self) -> None:
        obj = frozendict[int, int]({1: 2, 3: 4})
        keys = obj.keys()
        assert len(keys) == 2
        assert list(keys) == [1, 3]

    def test_values(self) -> None:
        obj = frozendict[int, int]({1: 2, 3: 4})
        values = obj.values()
        assert len(values) == 2
        assert list(values) == [2, 4]

    def test_get(self) -> None:
        obj = frozendict[int, int]({1: 2})
        assert obj.get(1) == 2
        assert obj.get(3) is None
        assert obj.get(3, "foo") == "foo"

    def test_contains(self) -> None:
        obj = frozendict[int, int]({1: 2})
        assert 1 in obj
        assert 2 not in obj

    def test_len(self) -> None:
        assert len(frozendict({1: 2, 3: 4})) == 2

    def test_repr(self) -> None:
        assert repr(frozendict({1: 2})) == "frozendict({1: 2})"

    def test_pickle(self) -> None:
        obj = frozendict[int, int]({1: 2})
        restored = pickle.loads(pickle.dumps(obj))
        assert type(restored) is frozendict
        assert restored == obj

    def test_deepcopy_cyclic(self) -> None:
        items: list[object] = []
        obj = frozendict[str, list[object]](k=items)
        items.append(obj)
        copied = copy.deepcopy(obj)
        assert copied["k"][0] is copied
