from __future__ import annotations

import math
import re
import struct
import sys
from binascii import unhexlify
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from datetime import UTC, date, datetime, timedelta, timezone
from decimal import Decimal
from email.message import Message
from fractions import Fraction
from inspect import signature
from io import BytesIO, RawIOBase
from ipaddress import (
    IPv4Address,
    IPv4Interface,
    IPv4Network,
    IPv6Address,
    IPv6Interface,
    IPv6Network,
    ip_address,
    ip_interface,
    ip_network,
)
from pathlib import Path
from socket import socketpair
from time import perf_counter
from typing import IO, Any, NoReturn, cast
from uuid import UUID

import pytest
from _pytest.fixtures import FixtureRequest

from cbor2 import (
    CBORDecodeEOF,
    CBORDecodeError,
    CBORDecoder,
    CBORSimpleValue,
    CBORTag,
    dumps,
    load,
    loads,
    shareable_decoder,
    undefined,
)

if sys.version_info < (3, 15):
    from cbor2 import frozendict

DECODER_MAX_DEPTH = signature(loads).parameters["max_depth"].default


@pytest.fixture
def will_overflow() -> bytes:
    """
    Construct an array/string/bytes length which would cause a memory error
    on decode. This should be less than sys.maxsize (the max integer index).
    """
    bit_size = struct.calcsize("P") * 8
    huge_length = 1 << (bit_size - 8)
    return struct.pack("Q", huge_length)


class TestFpAttribute:
    def test_none(self) -> None:
        with pytest.raises(ValueError, match=r"fp must be a readable file-like object"):
            CBORDecoder(None)  # type: ignore[arg-type]

    def test_not_readable(self, tmp_path: Path) -> None:
        # Test for fp not being readable
        with (
            pytest.raises(ValueError, match=r"fp must be a readable file-like object"),
            tmp_path.joinpath("foo.cbor").open("wb") as fp,
        ):
            CBORDecoder(fp)

    def test_delete(self) -> None:
        decoder = CBORDecoder(BytesIO())
        with pytest.raises(AttributeError):
            del decoder.fp


class TestTagHookAttribute:
    def test_callable(self) -> None:
        def tag_hook(tag: CBORTag, immutable: bool) -> object:
            return tag.value

        decoder = CBORDecoder(BytesIO(), tag_hook=tag_hook)
        assert decoder.tag_hook is tag_hook

    def test_not_callable(self) -> None:
        with pytest.raises(TypeError, match="tag_hook must be callable or None"):
            CBORDecoder(BytesIO(), tag_hook="foo")  # type: ignore[arg-type]

    def test_delete(self) -> None:
        decoder = CBORDecoder(BytesIO())
        with pytest.raises(AttributeError):
            del decoder.tag_hook


class TestObjectHookAttribute:
    def test_success(self) -> None:
        def object_hook(value: Mapping[Any, Any], immutable: bool) -> Mapping[Any, Any]:
            return value

        decoder = CBORDecoder(BytesIO(), object_hook=object_hook)
        assert decoder.object_hook is object_hook

    def test_not_callable(self) -> None:
        with pytest.raises(TypeError, match="object_hook must be callable or None"):
            CBORDecoder(BytesIO(), object_hook="foo")  # type: ignore[arg-type]

    def test_delete(self) -> None:
        decoder = CBORDecoder(BytesIO())
        with pytest.raises(AttributeError):
            del decoder.object_hook


class TestStrErrorsAttribute:
    @pytest.mark.parametrize(
        "str_errors", ["strict", "replace", "ignore", "backslashreplace", "surrogateescape"]
    )
    def test_success(self, str_errors: str) -> None:
        decoder = CBORDecoder(BytesIO(), str_errors=str_errors)
        assert decoder.str_errors == str_errors

    def test_invalid(self) -> None:
        with pytest.raises(ValueError, match="invalid str_errors value: 'foo'"):
            CBORDecoder(BytesIO(), str_errors="foo")

    @pytest.mark.parametrize(
        "mode, expected",
        [
            ("strict", None),  # Should raise exception
            ("replace", "hello\ufffdworld"),  # Should replace invalid byte with U+FFFD
        ],
        ids=["strict_mode", "replace_mode"],
    )
    def test_str_errors_handling(self, mode: str, expected: str | None) -> None:
        invalid_utf8 = b"\x6bhello\xffworld"  # \xFF is invalid UTF-8

        if expected is None:
            with pytest.raises(CBORDecodeError, match="error decoding text string"):
                loads(invalid_utf8, str_errors=mode)
        else:
            result = loads(invalid_utf8, str_errors=mode)
            assert result == expected
            assert len(result) == 11
            assert result[5] == "\ufffd"

    def test_str_errors_long_string_over_65536_bytes(self) -> None:
        """Issue #255: str_errors not respected for strings >65536 bytes."""
        # 65537 bytes: 65536 'a' + 1 invalid UTF-8 byte
        payload = unhexlify("7a00010001" + "61" * 65536 + "c3")
        result = loads(payload, str_errors="replace")
        assert len(result) == 65537
        assert result[-1] == "\ufffd"

    def test_str_errors_long_string_invalid_middle(self) -> None:
        """Test str_errors with invalid UTF-8 in the middle of a long string."""
        # 65536 'a' + invalid byte + 65536 'b' = 131073 bytes
        payload = unhexlify("7a00020001" + "61" * 65536 + "c3" + "62" * 65536)
        result = loads(payload, str_errors="replace")
        assert len(result) == 131073
        assert result[65536] == "\ufffd"
        assert result[:65536] == "a" * 65536
        assert result[65537:] == "b" * 65536


def test_allow_indefinite() -> None:
    decoder = CBORDecoder(BytesIO(unhexlify("7f6177ff")), allow_indefinite=False)
    assert not decoder.allow_indefinite
    with pytest.raises(CBORDecodeError, match="encountered indefinite length"):
        decoder.decode()


class TestAllowDuplicateKeys:
    def test_default(self) -> None:
        decoder = CBORDecoder(BytesIO())
        assert decoder.allow_duplicate_keys

    def test_false(self) -> None:
        decoder = CBORDecoder(BytesIO(), allow_duplicate_keys=False)
        assert not decoder.allow_duplicate_keys

    def test_default_allows_duplicates(self) -> None:
        # Definite map {"a": 1, "a": 2} — last value wins
        assert loads(unhexlify("a2616101616102")) == {"a": 2}

    @pytest.mark.parametrize(
        "payload",
        [
            pytest.param("a2616101616102", id="definite"),
            pytest.param("bf616101616102ff", id="indefinite"),
        ],
    )
    @pytest.mark.parametrize("immutable", [False, True])
    def test_raises_on_duplicate(self, payload: str, immutable: bool) -> None:
        with pytest.raises(CBORDecodeError, match="Duplicate map key: 'a'"):
            loads(unhexlify(payload), allow_duplicate_keys=False, immutable=immutable)

    @pytest.mark.parametrize("immutable", [False, True])
    def test_raises_on_duplicate_int_and_simple_value(self, immutable: bool) -> None:
        # {5: 1, simple(5): 2}: the integer 5 and simple value 5 compare equal, so this is a
        # duplicate key and must be rejected rather than kept as two distinct entries
        with pytest.raises(CBORDecodeError, match="Duplicate map key"):
            loads(unhexlify("a20501e502"), allow_duplicate_keys=False, immutable=immutable)

    def test_container_key_not_in_error(self) -> None:
        # {(1,): 1, (1,): 2}
        with pytest.raises(CBORDecodeError, match="Duplicate map key: value of type tuple"):
            loads(unhexlify("a2810101810102"), allow_duplicate_keys=False)


class TestStrictHashableTypes:
    def test_default(self) -> None:
        decoder = CBORDecoder(BytesIO())
        assert not decoder.strict_hashable_types

    def test_true(self) -> None:
        decoder = CBORDecoder(BytesIO(), strict_hashable_types=True)
        assert decoder.strict_hashable_types

    @pytest.mark.parametrize(
        "payload, expected",
        [
            pytest.param("a10102", {1: 2}, id="map"),
            pytest.param("d9010281f5", {True}, id="set"),
        ],
    )
    def test_default_allows_any_type(self, payload: str, expected: object) -> None:
        assert loads(unhexlify(payload)) == expected

    @pytest.mark.parametrize(
        "payload, expected",
        [
            pytest.param("a2616101416202", {"a": 1, b"b": 2}, id="definite_map"),
            pytest.param("bf616101416202ff", {"a": 1, b"b": 2}, id="indefinite_map"),
            pytest.param("a17f6161ff01", {"a": 1}, id="indefinite_string_key"),
            pytest.param("a1d81c616101", {"a": 1}, id="shareable_string_key"),
            pytest.param("d901028261614161", {"a", b"a"}, id="definite_set"),
            pytest.param("d901029f61614161ff", {"a", b"a"}, id="indefinite_set"),
            pytest.param("d9010280", set(), id="empty_set"),
        ],
    )
    @pytest.mark.parametrize("immutable", [False, True])
    def test_allows_strings(self, payload: str, expected: object, immutable: bool) -> None:
        assert (
            loads(unhexlify(payload), strict_hashable_types=True, immutable=immutable) == expected
        )

    @pytest.mark.parametrize(
        "payload, typename",
        [
            pytest.param("a10102", "int", id="int"),
            pytest.param("a12001", "int", id="negint"),
            pytest.param("a1f93c0001", "float", id="float"),
            pytest.param("a1f501", "bool", id="bool"),
            pytest.param("a1f601", "NoneType", id="null"),
            pytest.param("a1820102f6", "tuple", id="array"),
            pytest.param("a1c11a514b67b001", "datetime", id="datetime"),
            pytest.param("bf0102ff", "int", id="indefinite"),
        ],
    )
    @pytest.mark.parametrize("immutable", [False, True])
    def test_rejects_map_key(self, payload: str, typename: str, immutable: bool) -> None:
        with pytest.raises(
            CBORDecodeError,
            match=f"error decoding map: map key must be a text string or byte string, not "
            f"{typename}",
        ):
            loads(unhexlify(payload), strict_hashable_types=True, immutable=immutable)

    @pytest.mark.parametrize(
        "payload, typename",
        [
            pytest.param("d9010282616101", "int", id="int"),
            pytest.param("d9010281f93c00", "float", id="float"),
            pytest.param("d9010281f6", "NoneType", id="null"),
            pytest.param("d90102818101", "tuple", id="array"),
            pytest.param("d901029f6161f5ff", "bool", id="indefinite"),
        ],
    )
    @pytest.mark.parametrize("immutable", [False, True])
    def test_rejects_set_element(self, payload: str, typename: str, immutable: bool) -> None:
        with pytest.raises(
            CBORDecodeError,
            match=f"error decoding set: set element must be a text string or byte string, not "
            f"{typename}",
        ):
            loads(unhexlify(payload), strict_hashable_types=True, immutable=immutable)

    @pytest.mark.parametrize(
        "payload",
        [
            pytest.param("d90102a1616101", id="map"),
            pytest.param("d90102626162", id="string"),
        ],
    )
    @pytest.mark.parametrize("immutable", [False, True])
    def test_rejects_non_array_set(self, payload: str, immutable: bool) -> None:
        # Without the array requirement, set.update() would iterate over the map keys or the
        # characters of the string, bypassing the element type check
        with pytest.raises(
            CBORDecodeError, match="error decoding set: input value must be an array"
        ):
            loads(unhexlify(payload), strict_hashable_types=True, immutable=immutable)

    @pytest.mark.parametrize(
        "payload, description",
        [
            pytest.param("a1d91770616101", "map key", id="map"),
            pytest.param("d9010281d917706161", "set element", id="set"),
        ],
    )
    def test_rejects_str_subclass(self, payload: str, description: str) -> None:
        class MyStr(str):
            pass

        def tag_hook(tag: CBORTag, immutable: bool) -> object:
            return MyStr(tag.value)

        # {6000("a"): 1} and set([6000("a")])
        with pytest.raises(
            CBORDecodeError,
            match=f"{description} must be a text string or byte string, not MyStr",
        ):
            loads(unhexlify(payload), strict_hashable_types=True, tag_hook=tag_hook)


def test_readonly_attributes() -> None:
    decoder = CBORDecoder(BytesIO())
    assert decoder.read_size == 4096
    assert decoder.max_depth == DECODER_MAX_DEPTH


def test_read() -> None:
    with BytesIO(b"foobar") as stream:
        decoder = CBORDecoder(stream)
        assert decoder.read(3) == b"foo"
        assert decoder.read(3) == b"bar"

        with pytest.raises(TypeError):
            decoder.read("foo")  # type: ignore[arg-type]

        with pytest.raises(CBORDecodeError):
            decoder.read(10)


def test_short_reads_from_fp() -> None:
    # A raw file-like object may return fewer bytes than requested without being
    # at EOF; the decoder must keep reading instead of reporting a premature EOF
    class ShortReadStream(RawIOBase):
        def __init__(self, data: bytes) -> None:
            self._buffer = BytesIO(data)

        def readable(self) -> bool:
            return True

        def seekable(self) -> bool:
            return False

        def read(self, amount: int = -1) -> bytes:
            return self._buffer.read(min(amount, 1))

    data = {"hello": "world", "n": 123456}
    assert load(cast("IO[bytes]", ShortReadStream(dumps(data)))) == data

    with pytest.raises(CBORDecodeEOF):
        load(cast("IO[bytes]", ShortReadStream(dumps(data)[:5])))


@pytest.mark.skipif(sys.platform == "emscripten", reason="Sockets are not available on Emscripten")
def test_non_seekable_fp() -> None:
    sock1, sock2 = socketpair()
    with sock1, sock2:
        receiver = sock2.makefile("rb")
        sock1.sendall(b"\x01\x02extra")
        decoder = CBORDecoder(receiver)
        assert decoder.decode() == 1
        assert decoder.decode() == 2
        assert receiver.read(5) == b"extra"


class TestMaximumDepth:
    def test_default(self) -> None:
        with pytest.raises(
            CBORDecodeError,
            match=f"maximum container nesting depth \\({DECODER_MAX_DEPTH}\\) exceeded",
        ):
            loads(b"\x81" * (DECODER_MAX_DEPTH + 1) + b"\x80")

    def test_explicit(self) -> None:
        with pytest.raises(
            CBORDecodeError, match=r"maximum container nesting depth \(9\) exceeded"
        ):
            loads(b"\x81" * 10 + b"\x80", max_depth=9)

    @staticmethod
    def chained_shareables(count: int) -> bytes:
        # [28([0]), 28([29(0)]), 28([29(1)]), ...] where each shareable wraps the previous one,
        # creating an object graph as deep as the number of items with only a few frames
        payload = b"\x9f\xd8\x1c\x81\x00"
        for i in range(count - 1):
            payload += b"\xd8\x1c\x81\xd8\x1d" + dumps(i)

        return payload + b"\xff"

    def test_shared_references_within_limit(self) -> None:
        decoded = loads(self.chained_shareables(9), max_depth=10)
        assert decoded[1][0] is decoded[0]
        assert decoded[8][0] is decoded[7]

    def test_shared_references_exceed_limit(self) -> None:
        with pytest.raises(
            CBORDecodeError, match=r"maximum container nesting depth \(10\) exceeded"
        ):
            loads(self.chained_shareables(10), max_depth=10)

    def test_shared_references_in_map_key(self) -> None:
        # Hashing a deep enough tuple used as a map key would overflow the C stack
        payload = b"\xa1" + self.chained_shareables(DECODER_MAX_DEPTH) + b"\x00"
        with pytest.raises(
            CBORDecodeError,
            match=f"maximum container nesting depth \\({DECODER_MAX_DEPTH}\\) exceeded",
        ):
            loads(payload)

    def test_self_referential_tag_as_map_key(self) -> None:
        # 28(999(29(0))) with the outer tag as a map key: hashing the key recurses
        # into itself (GHSA-6rgc-8hxm-rj7p)
        payload = unhexlify("a1d81cd903e7d81d0001")
        with pytest.raises(CBORDecodeError, match="error decoding map") as excinfo:
            loads(payload)

        cause = excinfo.value.__cause__
        assert isinstance(cause, RuntimeError)
        assert "contains a reference to itself" in str(cause.__cause__)

    def test_self_referential_tag_as_set_element(self) -> None:
        # The same payload as a set element: hashing the element recurses into itself
        payload = unhexlify("d9010281d81cd903e7d81d00")
        with pytest.raises(CBORDecodeError, match="error decoding set") as excinfo:
            loads(payload)

        cause = excinfo.value.__cause__
        assert isinstance(cause, RuntimeError)
        assert "contains a reference to itself" in str(cause.__cause__)


def test_stream_position_after_decode() -> None:
    """Test that the stream position is exactly at the end of the decoded CBOR value."""
    # CBOR: integer 1, followed by non-CBOR data ("extra")
    stream = BytesIO(b"\x01extra")
    assert load(stream) == 1
    # Stream position should be exactly at the end of CBOR data
    assert stream.tell() == 1
    # Should be able to read the extra data
    assert stream.read() == b"extra"


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("00", 0),
        ("01", 1),
        ("0a", 10),
        ("17", 23),
        ("1818", 24),
        ("1819", 25),
        ("1864", 100),
        ("1903e8", 1000),
        ("1a000f4240", 1000000),
        ("1b000000e8d4a51000", 1000000000000),
        ("1bffffffffffffffff", 18446744073709551615),
        ("c249010000000000000000", 18446744073709551616),
        ("3bffffffffffffffff", -18446744073709551616),
        ("c349010000000000000000", -18446744073709551617),
        ("20", -1),
        ("29", -10),
        ("3863", -100),
        ("3903e7", -1000),
    ],
)
def test_integer(payload: str, expected: int) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


def test_invalid_integer_subtype() -> None:
    with pytest.raises(CBORDecodeError, match=r"unknown unsigned integer subtype 0x1c"):
        loads(b"\x1c")


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("f90000", 0.0),
        ("f98000", -0.0),
        ("f93c00", 1.0),
        ("fb3ff199999999999a", 1.1),
        ("f93e00", 1.5),
        ("f97bff", 65504.0),
        ("fa47c35000", 100000.0),
        ("fa7f7fffff", 3.4028234663852886e38),
        ("fb7e37e43c8800759c", 1.0e300),
        ("f90001", 5.960464477539063e-8),
        ("f90400", 0.00006103515625),
        ("f9c400", -4.0),
        ("fbc010666666666666", -4.1),
        ("f97c00", float("inf")),
        ("f9fc00", float("-inf")),
        ("fa7f800000", float("inf")),
        ("faff800000", float("-inf")),
        ("fb7ff0000000000000", float("inf")),
        ("fbfff0000000000000", float("-inf")),
    ],
)
def test_float(payload: str, expected: float) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize("payload", ["f97e00", "fa7fc00000", "fb7ff8000000000000"])
def test_float_nan(payload: str) -> None:
    decoded = loads(unhexlify(payload))
    assert math.isnan(decoded)


@pytest.fixture(
    params=[
        pytest.param(("f4", False), id="false"),
        pytest.param(("f5", True), id="true"),
        pytest.param(("f6", None), id="null"),
        pytest.param(("f7", "undefined"), id="undefined"),
    ],
)
def special_values(request: FixtureRequest) -> tuple[str, Any]:
    payload, expected = request.param
    if expected == "undefined":
        expected = undefined

    return payload, expected


def test_special(special_values: tuple[str, Any]) -> None:
    payload, expected = special_values
    decoded = loads(unhexlify(payload))
    assert decoded is expected


@pytest.mark.parametrize(
    "payload, expected",
    [
        pytest.param("40", b"", id="blank"),
        pytest.param("4401020304", b"\x01\x02\x03\x04", id="short"),
        pytest.param("5a00011170" + "12" * 70000, b"\x12" * 70000, id="long"),
    ],
)
def test_binary(payload: str, expected: bytes) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("60", ""),
        ("6161", "a"),
        ("6449455446", "IETF"),
        ("62225c", '"\\'),
        ("62c3bc", "\u00fc"),
        ("63e6b0b4", "\u6c34"),
        pytest.param("7a00010001" + "61" * 65535 + "c3b6", "a" * 65535 + "ö", id="split_unicode"),
    ],
)
def test_string(payload: str, expected: str) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize(
    "payload",
    [
        pytest.param("6198", id="short"),
        pytest.param("7a00010000" + "61" * 65535 + "c3", id="long"),
        pytest.param("7f6198ff", id="indefinite"),
    ],
)
def test_string_invalid_utf8(payload: str) -> None:
    with pytest.raises(CBORDecodeError, match="error decoding text string") as exc:
        loads(unhexlify(payload))

    assert isinstance(exc.value.__cause__, UnicodeDecodeError)


def test_string_oversized() -> None:
    with pytest.raises(CBORDecodeEOF, match="premature end of stream"):
        loads(unhexlify("aeaeaeaeaeaeaeaeae0108c29843d90100d8249f0000aeae00c26ca799"))


def test_string_issue_264_multiple_chunks_utf8_boundary() -> None:
    """Test for Issue #264: UTF-8 characters split across multiple 65536-byte chunk boundaries."""
    import struct

    # Construct: 65535 'a' + '€' (3 bytes) + 65533 'b' + '€' (3 bytes) + 100 'd'
    # Total: 131174 bytes, which spans 3 chunks (65536 + 65536 + 102)
    total_bytes = 65535 + 3 + 65533 + 3 + 100

    payload = b"\x7a" + struct.pack(">I", total_bytes)  # major type 3, 4-byte length
    payload += b"a" * 65535
    payload += "€".encode()  # U+20AC: E2 82 AC
    payload += b"b" * 65533
    payload += "€".encode()
    payload += b"d" * 100

    expected = "a" * 65535 + "€" + "b" * 65533 + "€" + "d" * 100

    result = loads(payload)
    assert result == expected
    assert len(result) == 131170  # 65535 + 1 + 65533 + 1 + 100 characters


def test_indefinite_bytestring_many_chunks() -> None:
    # An indefinite-length byte string assembled from many single-byte chunks used to be
    # concatenated with repeated "+", which is quadratic in the number of chunks. The time
    # bound is generous; only the quadratic behaviour blows past it.
    count = 400000
    payload = b"\x5f" + b"\x41\x2a" * count + b"\xff"
    start = perf_counter()
    result = loads(payload)
    assert perf_counter() - start < 2.0
    assert result == b"\x2a" * count


def test_indefinite_string_many_chunks() -> None:
    # Same quadratic concatenation issue for indefinite-length text strings; the final chunk
    # carries a multi-byte character to exercise the join path.
    count = 400000
    payload = b"\x7f" + b"\x61\x61" * (count - 1) + b"\x62\xc3\xb6" + b"\xff"
    start = perf_counter()
    result = loads(payload)
    assert perf_counter() - start < 2.0
    assert result == "a" * (count - 1) + "ö"


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("80", []),
        ("83010203", [1, 2, 3]),
        ("8301820203820405", [1, [2, 3], [4, 5]]),
        (
            "98190102030405060708090a0b0c0d0e0f101112131415161718181819",
            list(range(1, 26)),
        ),
    ],
)
def test_array(payload: str, expected: list[Any]) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize("payload, expected", [("a0", {}), ("a201020304", {1: 2, 3: 4})])
def test_map(payload: str, expected: dict[int, Any]) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


def test_nested_map() -> None:
    # Regression test for #295
    result = loads(unhexlify("a101a102a103f6"))
    assert result == {1: {2: {3: None}}}
    assert str(result) == "{1: {2: {3: None}}}"


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("a26161016162820203", {"a": 1, "b": [2, 3]}),
        ("826161a161626163", ["a", {"b": "c"}]),
        (
            "a56161614161626142616361436164614461656145",
            {"a": "A", "b": "B", "c": "C", "d": "D", "e": "E"},
        ),
    ],
)
def test_mixed_array_map(payload: str, expected: dict[str, Any]) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("5f42010243030405ff", b"\x01\x02\x03\x04\x05"),
        ("7f657374726561646d696e67ff", "streaming"),
        ("9fff", []),
        ("9f018202039f0405ffff", [1, [2, 3], [4, 5]]),
        ("9f01820203820405ff", [1, [2, 3], [4, 5]]),
        ("83018202039f0405ff", [1, [2, 3], [4, 5]]),
        ("83019f0203ff820405", [1, [2, 3], [4, 5]]),
        (
            "9f0102030405060708090a0b0c0d0e0f101112131415161718181819ff",
            list(range(1, 26)),
        ),
        ("bf61610161629f0203ffff", {"a": 1, "b": [2, 3]}),
        ("826161bf61626163ff", ["a", {"b": "c"}]),
        ("bf6346756ef563416d7421ff", {"Fun": True, "Amt": -2}),
        ("d901029f010203ff", {1, 2, 3}),
    ],
)
def test_streaming(payload: str, expected: object) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize(
    "payload",
    [
        "5f42010200",
        "7f63737472a0",
    ],
)
def test_bad_streaming_strings(payload: str) -> None:
    with pytest.raises(
        CBORDecodeError,
        match=r"non-(byte|text) string \(major type \d\) found in indefinite length (byte|text) string",
    ):
        loads(unhexlify(payload))


@pytest.mark.parametrize(
    "payload",
    [
        pytest.param("bf6161ff", id="mutable"),
        pytest.param("bf6161016162ff", id="mutable/after-pair"),
        pytest.param("d9010281bf6161016162ff", id="immutable"),
    ],
)
def test_indefinite_map_missing_value(payload: str) -> None:
    with pytest.raises(
        CBORDecodeError,
        match="missing value for key in indefinite-length map",
    ):
        loads(unhexlify(payload))


@pytest.mark.parametrize(
    "payload, allow_indefinite",
    [
        pytest.param("ff", True, id="top-level"),
        pytest.param("ff", False, id="top-level/indefinite-disabled"),
        pytest.param("8301ff02", True, id="definite-array"),
        pytest.param("a101ff", True, id="definite-map-value"),
        pytest.param("da000186a0ff", True, id="tag"),
        pytest.param("d9010aff", True, id="set"),
        pytest.param("d90100ff", True, id="string-namespace"),
    ],
)
def test_misplaced_break(payload: str, allow_indefinite: bool) -> None:
    # RFC 8949 section 3.2.1: a break stop code appearing where a data item is expected makes the
    # enclosing item ill-formed. It must never surface as the internal break marker sentinel.
    with pytest.raises(
        CBORDecodeError,
        match="break code encountered where a data item was expected",
    ):
        loads(unhexlify(payload), allow_indefinite=allow_indefinite)


@pytest.mark.parametrize(
    "payload, value",
    [
        ("e0", 0),
        ("e2", 2),
        ("f3", 19),
        ("f820", 32),
    ],
)
def test_simple_value(payload: str, value: int) -> None:
    wrapped = CBORSimpleValue(value)
    decoded = loads(unhexlify(payload))
    assert decoded == value
    assert decoded == wrapped


def test_simple_val_as_key() -> None:
    decoded = loads(unhexlify("A1F86301"))
    assert decoded == {CBORSimpleValue(99): 1}


@pytest.mark.parametrize("payload", ["f800", "f817", "f81f"])
def test_invalid_simple_value(payload: str) -> None:
    with pytest.raises(CBORDecodeError, match="invalid two-byte sequence for simple value"):
        loads(unhexlify(payload))


#
# Tests for extension tags
#


@pytest.mark.parametrize(
    "payload, expected",
    [
        pytest.param(
            "d903ec6a323031332d30332d3231",
            date(2013, 3, 21),
            id="date/string",
        ),
        pytest.param(
            "d8641945e8",
            date(2018, 12, 31),
            id="date/timestamp",
        ),
    ],
)
def test_date(payload: str, expected: date) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


def test_date_epoch_out_of_range() -> None:
    # A tag 100 payload of i32::MAX days used to overflow the internal "+ 719163" addition
    # (panicking under overflow-checked builds); it should raise a clean decode error instead.
    with pytest.raises(CBORDecodeError, match="error decoding epoch-form date") as excinfo:
        loads(unhexlify("d8641a7fffffff"))

    assert isinstance(excinfo.value.__cause__, (ValueError, OverflowError))


@pytest.mark.parametrize(
    "payload, expected",
    [
        pytest.param(
            "c074323031332d30332d32315432303a30343a30305a",
            datetime(2013, 3, 21, 20, 4, 0, tzinfo=UTC),
            id="datetime/utc",
        ),
        pytest.param(
            "c0781b323031332d30332d32315432303a30343a30302e3338303834315a",
            datetime(2013, 3, 21, 20, 4, 0, 380841, tzinfo=UTC),
            id="datetime+micro/utc",
        ),
        pytest.param(
            "c07819323031332d30332d32315432323a30343a30302b30323a3030",
            datetime(2013, 3, 21, 22, 4, 0, tzinfo=timezone(timedelta(hours=2))),
            id="datetime/eet",
        ),
        pytest.param(
            "c11a514b67b0",
            datetime(2013, 3, 21, 20, 4, 0, tzinfo=UTC),
            id="timestamp/utc",
        ),
        pytest.param(
            "c11a514b67b0",
            datetime(2013, 3, 21, 22, 4, 0, tzinfo=timezone(timedelta(hours=2))),
            id="timestamp/eet",
        ),
    ],
)
def test_datetime(payload: str, expected: datetime) -> None:
    decoded = loads(unhexlify(payload))
    assert decoded == expected


@pytest.mark.parametrize(
    "payload, expected",
    [
        (
            b"\xc0\x78\x162018-08-02T07:00:59.1Z",
            datetime(2018, 8, 2, 7, 0, 59, 100000, tzinfo=UTC),
        ),
        (
            b"\xc0\x78\x172018-08-02T07:00:59.01Z",
            datetime(2018, 8, 2, 7, 0, 59, 10000, tzinfo=UTC),
        ),
        (
            b"\xc0\x78\x182018-08-02T07:00:59.001Z",
            datetime(2018, 8, 2, 7, 0, 59, 1000, tzinfo=UTC),
        ),
        (
            b"\xc0\x78\x192018-08-02T07:00:59.0001Z",
            datetime(2018, 8, 2, 7, 0, 59, 100, tzinfo=UTC),
        ),
        (
            b"\xc0\x78\x1a2018-08-02T07:00:59.00001Z",
            datetime(2018, 8, 2, 7, 0, 59, 10, tzinfo=UTC),
        ),
        (
            b"\xc0\x78\x1b2018-08-02T07:00:59.000001Z",
            datetime(2018, 8, 2, 7, 0, 59, 1, tzinfo=UTC),
        ),
        (
            b"\xc0\x78\x1c2018-08-02T07:00:59.0000001Z",
            datetime(2018, 8, 2, 7, 0, 59, 0, tzinfo=UTC),
        ),
    ],
)
def test_datetime_secfrac(payload: bytes, expected: datetime) -> None:
    assert loads(payload) == expected


def test_datetime_secfrac_overflow() -> None:
    decoded = loads(b"\xc0\x78\x2c2018-08-02T07:00:59.100500999999999999+00:00")
    assert decoded == datetime(2018, 8, 2, 7, 0, 59, 100500, tzinfo=UTC)
    decoded = loads(b"\xc0\x78\x2c2018-08-02T07:00:59.999999999999999999+00:00")
    assert decoded == datetime(2018, 8, 2, 7, 0, 59, 999999, tzinfo=UTC)


def test_datetime_invalid_string() -> None:
    with pytest.raises(CBORDecodeError) as excinfo:
        loads(unhexlify("c06b303030302d3132332d3031"))

    assert isinstance(excinfo.value.__cause__, ValueError)
    assert str(excinfo.value.__cause__) == "Invalid isoformat string: '0000-123-01'"


@pytest.mark.parametrize(
    "payload",
    [
        pytest.param(b"\xc0\x732020-01-01T00:00:00", id="no-offset"),
        pytest.param(b"\xc0\x6a2020-01-01", id="date-only"),
    ],
)
def test_datetime_string_without_offset(payload: bytes) -> None:
    # RFC 3339 makes the UTC offset mandatory, so a tag 0 string that omits it must be
    # rejected rather than decoded as a naive datetime
    with pytest.raises(CBORDecodeError, match="missing UTC offset"):
        loads(payload)


def test_datetime_overflow() -> None:
    with pytest.raises(CBORDecodeError) as excinfo:
        loads(unhexlify("c11b9b9b9b0000000000"))

    assert isinstance(excinfo.value.__cause__, OverflowError)


def test_datetime_value_too_large() -> None:
    with pytest.raises(CBORDecodeError) as excinfo:
        loads(unhexlify("c11b1616161616161616161616161616"))

    assert excinfo.value.__cause__ is not None


def test_datetime_date_out_of_range() -> None:
    with pytest.raises(CBORDecodeError) as excinfo:
        loads(unhexlify("a6c11b00002401001b000000000000ff00"))

    # The exception raised by datetime.fromtimestamp() for an out-of-range
    # timestamp depends on the platform (OSError on Windows, OverflowError
    # with a 32-bit time_t, ValueError otherwise). Just call
    # datetime.fromtimestamp() to reproduce the exception flavor of the current
    # platform.
    with pytest.raises(Exception) as expected:
        datetime.fromtimestamp(0x2401001B0000, UTC)

    assert type(excinfo.value.__cause__) is expected.type


def test_datetime_timezone() -> None:
    decoded = loads(b"\xc0\x78\x192018-08-02T07:00:59+00:30")
    assert decoded == datetime(2018, 8, 2, 7, 0, 59, tzinfo=timezone(timedelta(minutes=30)))
    decoded = loads(b"\xc0\x78\x192018-08-02T07:00:59-00:30")
    assert decoded == datetime(2018, 8, 2, 7, 0, 59, tzinfo=timezone(timedelta(minutes=-30)))
    decoded = loads(b"\xc0\x78\x192018-08-02T07:00:59+01:30")
    assert decoded == datetime(2018, 8, 2, 7, 0, 59, tzinfo=timezone(timedelta(minutes=90)))
    decoded = loads(b"\xc0\x78\x192018-08-02T07:00:59-01:30")
    assert decoded == datetime(2018, 8, 2, 7, 0, 59, tzinfo=timezone(timedelta(minutes=-90)))


def test_positive_bignum() -> None:
    # Example from RFC 8949 section 3.4.3.
    decoded = loads(unhexlify("c249010000000000000000"))
    assert decoded == 18446744073709551616


def test_negative_bignum() -> None:
    decoded = loads(unhexlify("c349010000000000000000"))
    assert decoded == -18446744073709551617


@pytest.mark.parametrize(
    "payload, typename",
    [
        pytest.param("c28105", "positive", id="positive_array"),
        pytest.param("c2a10509", "positive", id="positive_map"),
        pytest.param("c38100", "negative", id="negative_array"),
        pytest.param("c3a10509", "negative", id="negative_map"),
    ],
)
def test_bignum_non_bytestring(payload: str, typename: str) -> None:
    # Tags 2 and 3 must enclose a byte string; int.from_bytes() also accepts an array (or a
    # map, whose keys it iterates), so these malformed payloads must be rejected, not coerced.
    with pytest.raises(
        CBORDecodeError,
        match=f"error decoding {typename} bignum: bignum value must be a byte string, not <class ",
    ):
        loads(unhexlify(payload))


def test_fraction() -> None:
    decoded = loads(unhexlify("c48221196ab3"))
    assert decoded == Decimal("273.15")


def test_decimal_precision() -> None:
    decoded = loads(unhexlify("c482384dc252011f1fe37d0c70ff50456ba8b891997b07d6"))
    assert decoded == Decimal("9.7703426561852468194804075821069770622934E-38")


def test_bigfloat() -> None:
    decoded = loads(unhexlify("c5822003"))
    assert decoded == Decimal("1.5")


def test_bigfloat_precision() -> None:
    # Regression test for #394
    assert loads(unhexlify("c58200c24d10000000000000000000000001")) == 2**100 + 1
    assert loads(unhexlify("c582386301")) == Fraction(1, 2**100)


@pytest.mark.parametrize(
    "prefix, suffix, typename",
    [
        pytest.param("c48200c2", "", "decimal fraction", id="fraction_mantissa"),
        pytest.param("c58200c2", "", "bigfloat", id="bigfloat_mantissa"),
        pytest.param("c582c3", "01", "bigfloat", id="bigfloat_exponent"),
    ],
)
def test_decimal_integer_too_long(prefix: str, suffix: str, typename: str) -> None:
    # A 2000-byte integer has more digits than Python's integer string conversion limit
    payload = unhexlify(f"{prefix}5907d0{'ff' * 2000}{suffix}")
    with pytest.raises(CBORDecodeError, match=f"error decoding {typename}"):
        loads(payload)


@pytest.mark.parametrize(
    "payload, typename, field",
    [
        pytest.param(
            "c48200fb3ff8000000000000",
            "decimal fraction",
            "mantissa",
            id="fraction_mantissa_float",
        ),
        pytest.param(
            "c482fb3ff800000000000001",
            "decimal fraction",
            "exponent",
            id="fraction_exponent_float",
        ),
        pytest.param("c482f501", "decimal fraction", "exponent", id="fraction_exponent_bool"),
        pytest.param(
            "c58200fb3ff8000000000000", "bigfloat", "mantissa", id="bigfloat_mantissa_float"
        ),
        pytest.param(
            "c582fb3ff800000000000001", "bigfloat", "exponent", id="bigfloat_exponent_float"
        ),
    ],
)
def test_decimal_payload_non_integer(payload: str, typename: str, field: str) -> None:
    # Regression test for #350
    with pytest.raises(
        CBORDecodeError,
        match=f"error decoding {typename}: {field} must be an integer, not <class ",
    ):
        loads(unhexlify(payload))


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("d9a7f882f90000f90000", 0.0j),
        ("d9a7f882fb0000000000000000fb0000000000000000", 0.0j),
        ("d9a7f882f98000f98000", -0.0j),
        ("d9a7f882f90000f93c00", 1.0j),
        ("d9a7f882fb0000000000000000fb3ff199999999999a", 1.1j),
        ("d9a7f882f93e00f93e00", 1.5 + 1.5j),
        ("d9a7f882f97bfff97bff", 65504.0 + 65504.0j),
        ("d9a7f882fa47c35000fa47c35000", 100000.0 + 100000.0j),
        ("d9a7f882f90000fb7e37e43c8800759c", 1.0e300j),
        ("d9a7f882f90000f90001", 5.960464477539063e-8j),
        ("d9a7f882f90000f90400", 0.00006103515625j),
        ("d9a7f882f90000f9c400", -4.0j),
        ("d9a7f882f90000fbc010666666666666", -4.1j),
        ("d9a7f882f90000f97c00", complex(0.0, float("inf"))),
        ("d9a7f882f97c00f90000", complex(float("inf"), 0.0)),
        ("d9a7f882f90000f9fc00", complex(0.0, float("-inf"))),
        ("d9a7f882f90000fa7f800000", complex(0.0, float("inf"))),
        ("d9a7f882f90000faff800000", complex(0.0, float("-inf"))),
        ("d9a7f882f97e00fb0000000000000000", complex(float("nan"), 0.0)),
        ("d9a7f882fb0000000000000000f97e00", complex(0.0, float("nan"))),
        ("d9a7f882f97e00f97e00", complex(float("nan"), float("nan"))),
    ],
)
def test_complex(payload: str, expected: complex) -> None:
    decoded = loads(unhexlify(payload))
    if math.isnan(expected.real):
        assert math.isnan(decoded.real)
    else:
        assert expected.real == decoded.real

    if math.isnan(expected.imag):
        assert math.isnan(decoded.imag)
    else:
        assert expected.imag == decoded.imag


def test_rational() -> None:
    decoded = loads(unhexlify("d81e820205"))
    assert decoded == Fraction(2, 5)


def test_rational_invalid_iterable() -> None:
    with pytest.raises(CBORDecodeError, match="error decoding rational") as exc_info:
        loads(unhexlify("d81e01"))

    assert isinstance(exc_info.value.__cause__, TypeError)
    assert str(exc_info.value.__cause__) == "input value must be an array"


def test_rational_zero_denominator() -> None:
    with pytest.raises(CBORDecodeError, match="error decoding rational") as exc:
        loads(unhexlify("d81e820100"))

    assert isinstance(exc.value.__cause__, ZeroDivisionError)


@pytest.mark.parametrize(
    "payload, field",
    [
        pytest.param("d81e82f502", "numerator", id="numerator_bool"),
        pytest.param("d81e8201f5", "denominator", id="denominator_bool"),
    ],
)
def test_rational_payload_non_integer(payload: str, field: str) -> None:
    with pytest.raises(
        CBORDecodeError,
        match=f"error decoding rational: {field} must be an integer, not <class ",
    ):
        loads(unhexlify(payload))


def test_regex() -> None:
    decoded = loads(unhexlify("d8236d68656c6c6f2028776f726c6429"))
    expr = re.compile("hello (world)")
    assert decoded == expr


def test_regex_unbalanced_parentheses() -> None:
    with pytest.raises(CBORDecodeError, match="error decoding regular expression") as exc:
        loads(unhexlify("d8236c68656c6c6f2028776f726c64"))

    assert isinstance(exc.value.__cause__, re.error)


def test_mime() -> None:
    decoded = loads(
        unhexlify(
            "d824787b436f6e74656e742d547970653a20746578742f706c61696e3b20636861727365743d2269736f"
            "2d383835392d3135220a4d494d452d56657273696f6e3a20312e300a436f6e74656e742d5472616e7366"
            "65722d456e636f64696e673a2071756f7465642d7072696e7461626c650a0a48656c6c6f203d41347572"
            "6f"
        )
    )
    assert isinstance(decoded, Message)
    assert decoded.get_payload() == "Hello =A4uro"


def test_mime_invalid_type() -> None:
    with pytest.raises(CBORDecodeError, match="error decoding MIME message") as exc:
        loads(unhexlify("d82401"))

    assert isinstance(exc.value.__cause__, TypeError)


def test_uuid() -> None:
    decoded = loads(unhexlify("d825505eaffac8b51e480581277fdcc7842faf"))
    assert decoded == UUID(hex="5eaffac8b51e480581277fdcc7842faf")


def test_uuid_invalid_length() -> None:
    with pytest.raises(CBORDecodeError, match="error decoding UUID") as exc:
        loads(unhexlify("d8254f5eaffac8b51e480581277fdcc7842f"))

    assert isinstance(exc.value.__cause__, ValueError)


@pytest.mark.parametrize(
    "payload",
    [pytest.param("d82501", id="integer"), pytest.param("d82590" + "01" * 16, id="array")],
)
def test_uuid_invalid_type(payload: str) -> None:
    with pytest.raises(CBORDecodeError, match="error decoding UUID") as exc:
        loads(unhexlify(payload))

    assert isinstance(exc.value.__cause__, TypeError)


@pytest.mark.parametrize(
    "payload, expected",
    [
        pytest.param("d83444c0000201", IPv4Address("192.0.2.1"), id="ipv4addr"),
        pytest.param("d83482181843c00002", IPv4Network("192.0.2.0/24"), id="ipv4net"),
        pytest.param("d8348244c00002011818", IPv4Interface("192.0.2.1/24"), id="ipv4if"),
        pytest.param(
            "d8365020010db81234deedbeefcafefacefeed",
            IPv6Address("2001:0db8:1234:deed:beef:cafe:face:feed"),
            id="ipv6addr",
        ),
        pytest.param(
            "d8368218304620010db81234",
            IPv6Network("2001:db8:1234::/48"),
            id="ipv6net",
        ),
        pytest.param(
            "d8368350fe8000000000020202fffffffe03030318404465746830",
            IPv6Interface("fe80::202:2ff:ffff:fe03:303%eth0/64"),
            id="ipv6if_str_zoneid",
        ),
        pytest.param(
            "d8368350fe8000000000020202fffffffe030303184002",
            IPv6Interface("fe80::202:2ff:ffff:fe03:303%2/64"),
            id="ipv6if_num_zoneid",
        ),
        pytest.param(
            "d8368350fe8000000000020202fffffffe030303f64465746830",
            IPv6Address("fe80::202:2ff:ffff:fe03:303%eth0"),
            id="ipv6addr_str_zoneid",
        ),
        pytest.param(
            "d8368350fe8000000000020202fffffffe030303f64132",
            IPv6Address("fe80::202:2ff:ffff:fe03:303%2"),
            id="ipv6addr_num_zoneid",
        ),
    ],
)
def test_ipaddress(payload: bytes, expected: Any) -> None:
    assert loads(unhexlify(payload)) == expected


@pytest.mark.parametrize(
    "payload, pattern",
    [
        pytest.param("d83482181846c0000200ffff", "IPv4 network is too long", id="ipv4"),
        pytest.param(
            "d8368218305220010db81234" + "00" * 10 + "ffff",
            "IPv6 network is too long",
            id="ipv6",
        ),
    ],
)
def test_ipnetwork_address_too_long(payload: str, pattern: str) -> None:
    with pytest.raises(CBORDecodeError, match=pattern):
        loads(unhexlify(payload))


class TestDeprecatedIPAddress:
    @pytest.mark.parametrize(
        "payload, expected",
        [
            pytest.param("d9010444c00a0a01", ip_address("192.10.10.1"), id="ipv4"),
            pytest.param(
                "d901045020010db885a3000000008a2e03707334",
                ip_address("2001:db8:85a3::8a2e:370:7334"),
                id="ipv6",
            ),
            pytest.param(
                "d9010446010203040506", CBORTag(260, b"\x01\x02\x03\x04\x05\x06"), id="mac"
            ),
        ],
    )
    def test_valid(self, payload: str, expected: Any) -> None:
        assert loads(unhexlify(payload)) == expected

    @pytest.mark.parametrize("payload", ["d9010443c00a0a", "d9010401"])
    def test_invalid(self, payload: str) -> None:
        with pytest.raises(CBORDecodeError, match="error decoding IP address"):
            loads(unhexlify(payload))


class TestDeprecatedIPNetwork:
    @pytest.mark.parametrize(
        "payload, expected",
        [
            pytest.param("D90105A144C0A800001818", ip_network("192.168.0.0/24"), id="ipv4_net"),
            pytest.param("d90105a144c0a800641818", ip_interface("192.168.0.100/24"), id="ipv4_if"),
            pytest.param(
                "d90105a15020010db885a3000000008a2e000000001860",
                ip_network("2001:db8:85a3:0:0:8a2e::/96"),
                id="ipv6_net",
            ),
        ],
    )
    def test_valid(self, payload: str, expected: Any) -> None:
        assert loads(unhexlify(payload)) == expected

    @pytest.mark.parametrize(
        "payload, pattern",
        [
            pytest.param(
                "d90105a244c0a80064181844c0a800001818",
                "invalid input map length for IP network: 2",
                id="length",
            ),
            pytest.param(
                "d90105a144c0a80064420102",
                r"invalid mask length for IP network: b'\\x01\\x02'",
                id="mask",
            ),
            pytest.param(
                "d90105a144c0a800648101",
                "invalid mask length for IP network: value of type tuple",
                id="mask_container",
            ),
            pytest.param(
                "d90105a1810101",
                "invalid address for IP network: value of type tuple",
                id="address_container",
            ),
        ],
    )
    def test_invalid(self, payload: str, pattern: str) -> None:
        with pytest.raises(CBORDecodeError, match=pattern):
            loads(unhexlify(payload))


class TestSharedReference:
    def test_bad_reference(self) -> None:
        with pytest.raises(CBORDecodeError, match="shared reference 5 not found"):
            loads(unhexlify("d81d05"))

    def test_uninitialized(self) -> None:
        with pytest.raises(CBORDecodeError, match="shared value 0 has not been initialized"):
            loads(unhexlify("D90102D81C8181D81D00"))

    def test_immutable(self) -> None:
        # a = (1, 2, 3)
        # b = ((a, a), a)
        # data = dumps(set(b))
        decoded = loads(unhexlify("d90102d81c82d81c82d81c83010203d81d02d81d02"))
        a = next(item for item in decoded if len(item) == 3)
        b = next(item for item in decoded if len(item) == 2)
        assert decoded == {(a, a), a}
        assert b[0] is a
        assert b[1] is a

    def test_cyclic_array(self) -> None:
        decoded = loads(unhexlify("d81c81d81d00"))
        assert decoded == [decoded]

    def test_cyclic_map(self) -> None:
        decoded = loads(unhexlify("d81ca100d81d00"))
        assert decoded == {0: decoded}

    def test_nested_shareable_in_array(self) -> None:
        decoded = loads(unhexlify("82d81c82d81c61616162d81d00"))
        assert decoded == [["a", "b"], ["a", "b"]]
        assert decoded[0] is decoded[1]

    @pytest.mark.parametrize(
        "immutable", [pytest.param(False, id="mutable"), pytest.param(True, id="immutable")]
    )
    def test_object_hook(self, immutable: bool) -> None:
        class DummyType:
            def __init__(self, state: Mapping[Any, Any], immutable: bool) -> None:
                self.state = state

        # [shareable({"a": 1}), sharedref(0)]
        payload = unhexlify("82d81ca1616101d81d00")
        decoded = loads(payload, object_hook=DummyType, immutable=immutable)
        assert isinstance(decoded[0], DummyType)
        assert decoded[1] is decoded[0]

    @pytest.mark.parametrize(
        "immutable", [pytest.param(False, id="mutable"), pytest.param(True, id="immutable")]
    )
    def test_tag_hook(self, immutable: bool) -> None:
        def tag_hook(tag: CBORTag, immutable: bool) -> Any:
            return [tag.tag, tag.value]

        # [shareable(6000("Hello")), sharedref(0)]
        payload = unhexlify("82d81cd917706548656c6c6fd81d00")
        decoded = loads(payload, tag_hook=tag_hook, immutable=immutable)
        assert decoded[0] == [6000, "Hello"]
        assert decoded[1] is decoded[0]

    def test_value_sharing_attribute(self) -> None:
        assert CBORDecoder(BytesIO()).value_sharing
        assert not CBORDecoder(BytesIO(), value_sharing=False).value_sharing

    def test_value_sharing_disabled(self) -> None:
        # [shareable([]), sharedref(0)]
        with pytest.raises(
            CBORDecodeError,
            match="encountered a shared reference but value sharing has been disabled",
        ):
            loads(unhexlify("82d81c80d81d00"), value_sharing=False)

    def test_value_sharing_disabled_unreferenced(self) -> None:
        # shareable([shareable([])])
        assert loads(unhexlify("d81c81d81c80"), value_sharing=False) == [[]]


class TestStringReference:
    def test_string_ref(self) -> None:
        decoded = loads(unhexlify("d9010085656669727374d81900667365636f6e64d81900d81901"))
        assert isinstance(decoded, list)
        assert decoded == ["first", "first", "second", "first", "second"]

    def test_ref_outside_of_namespace(self) -> None:
        with pytest.raises(CBORDecodeError, match="string reference outside of namespace$"):
            loads(unhexlify("85656669727374d81900667365636f6e64d81900d81901"))

    def test_invalid_string_ref(self) -> None:
        with pytest.raises(CBORDecodeError, match="string reference 3 not found$"):
            loads(unhexlify("d9010086656669727374d81900667365636f6e64d81900d81901d81903"))

    def test_string_ref_long_text_string(self) -> None:
        """Regression test for #308."""
        big_string = "a" * 65537
        payload = (
            b"\xd9\x01\x00"  # tag 256 (string namespace)
            b"\x82"  # array of 2
            b"\x7a"
            + struct.pack(">I", 65537)  # text string, 4-byte length
            + big_string.encode("ascii")  # 65537 bytes of 'a'
            + b"\xd8\x19\x00"  # tag 25, value 0 (string reference to index 0)
        )
        assert loads(payload) == [big_string, big_string]

    def test_string_ref_namespace_index_over_65536(self) -> None:
        """
        A reference at namespace index 65536 occupies 7 bytes (tag 25 + 4-byte uint), so a
        6-byte string at that index must not be registered, matching the encoder.

        """
        payload = (
            b"\xd9\x01\x00"  # tag 256 (string namespace)
            b"\x9f"  # indefinite-length array
            + (b"\x6b" + b"a" * 11) * 65536  # fill the namespace to index 65536
            + b"\x66"
            + b"b" * 6  # 6-byte string at index 65536 (must NOT be registered)
            + b"\x67"
            + b"c" * 7  # 7-byte string registered at index 65536 instead
            + b"\xd8\x19\x1a"
            + struct.pack(">I", 65536)  # reference to index 65536
            + b"\xff"  # break
        )
        assert loads(payload)[-1] == "ccccccc"


@pytest.mark.parametrize(
    "payload, expected",
    [
        pytest.param("d9d9f71903e8", 1000, id="self_describe_cbor+int"),
        pytest.param(
            "d9d9f7c249010000000000000000",
            18446744073709551616,
            id="self_describe_cbor+positive_bignum",
        ),
    ],
)
def test_self_describe_cbor(payload: str, expected: object) -> None:
    assert loads(unhexlify(payload)) == expected


def test_unhandled_tag() -> None:
    """
    Test that a tag is simply ignored and its associated value returned if there is no special
    handling available for it.

    """
    decoded = loads(unhexlify("d917706548656c6c6f"))
    assert decoded == CBORTag(6000, "Hello")


def test_premature_end_of_stream() -> None:
    """
    Test that the decoder detects a situation where read() returned fewer than expected bytes.

    """
    with pytest.raises(
        CBORDecodeEOF,
        match=r"premature end of stream \(expected to read at least 1 bytes, got 0 instead\)",
    ):
        loads(unhexlify("437879"))


def test_tag_hook() -> None:
    def reverse(tag: CBORTag, immutable: bool) -> Any:
        assert tag.tag == 6000
        return tag.value[::-1]

    decoded = loads(unhexlify("d917706548656c6c6f"), tag_hook=reverse)
    assert decoded == "olleH"


def test_object_hook() -> None:
    class DummyType:
        def __init__(self, state: Mapping[Any, Any], immutable: bool) -> None:
            self.state = state

    payload = unhexlify("A2616103616205")
    decoded = loads(payload, object_hook=DummyType)
    assert isinstance(decoded, DummyType)
    assert decoded.state == {"a": 3, "b": 5}


def test_object_hook_exception() -> None:
    def object_hook(data: Mapping[Any, Any], immutable: bool) -> NoReturn:
        raise RuntimeError("foo")

    payload = unhexlify("A2616103616205")
    with pytest.raises(CBORDecodeError) as exc_info:
        loads(payload, object_hook=object_hook)

    assert isinstance(exc_info.value.__cause__, RuntimeError)
    assert exc_info.value.__cause__.args[0] == "foo"


class TestCustomDecoder:
    def test_success(self) -> None:
        def custom_set_decoder(value: Any, immutable: bool) -> Any:
            return frozenset(value) if immutable else set(value)

        payload = unhexlify("d9010283050763666f6f")
        assert loads(payload, semantic_decoders={258: custom_set_decoder}) == {5, 7, "foo"}
        assert loads(
            payload, semantic_decoders={258: custom_set_decoder}, immutable=True
        ) == frozenset((5, 7, "foo"))

    def test_cyclic_reference(self) -> None:
        @dataclass
        class CustomContainer:
            value: Any

        @shareable_decoder(name="custom container")
        def custom_decoder(
            immutable: bool,
        ) -> tuple[CustomContainer | None, Callable[[Any], Any]]:
            container = None if immutable else CustomContainer(None)

            def callback(item: Any) -> CustomContainer:
                if container is None:
                    return CustomContainer(item)
                else:
                    container.value = item
                    return container

            return container, callback

        payload = unhexlify("d81cda00013880d81d00")
        retval = loads(payload, semantic_decoders={80_000: custom_decoder})
        assert retval.value is retval

    @pytest.mark.parametrize(
        "immutable, expected_value",
        [
            pytest.param(False, [1, 2], id="mutable"),
            pytest.param(True, (1, 2), id="immutable"),
        ],
    )
    def test_immutable_flag(self, immutable: bool, expected_value: Any) -> None:
        @dataclass
        class CustomContainer:
            value: tuple[Any, ...] | list[Any]

        @shareable_decoder(name="custom container", immutable=immutable)
        def custom_decoder(
            immutable: bool,
        ) -> tuple[CustomContainer | None, Callable[[Any], Any]]:
            def callback(item: Any) -> CustomContainer:
                return CustomContainer(item)

            return None, callback

        payload = unhexlify("da00013880820102")
        retval = loads(payload, semantic_decoders={80_000: custom_decoder})
        assert isinstance(retval, CustomContainer)
        assert retval.value == expected_value

    @pytest.mark.parametrize(
        "name, expected_typename",
        [
            pytest.param(None, "semantic tag 80000"),
            pytest.param("custom container", "custom container"),
        ],
    )
    def test_error_in_callback(self, name: str | None, expected_typename: str) -> None:
        @shareable_decoder(name=name)
        def custom_decoder(immutable: bool) -> tuple[None, Callable[[Any], Any]]:
            def callback(item: Any) -> NoReturn:
                raise RuntimeError("foo")

            return None, callback

        payload = unhexlify("da000138806474657374")
        with pytest.raises(
            CBORDecodeError, match=f"error decoding {expected_typename}"
        ) as exc_info:
            loads(payload, semantic_decoders={80_000: custom_decoder})

        assert isinstance(exc_info.value.__cause__, RuntimeError)
        assert str(exc_info.value.__cause__) == "foo"


def test_load_from_file(tmp_path: Path) -> None:
    path = tmp_path / "testdata.cbor"
    path.write_bytes(b"\x82\x01\x0a")
    with path.open("rb") as fp:
        obj = load(fp)

    assert obj == [1, 10]


def test_nested_dict() -> None:
    value = loads(unhexlify("A1D9177082010201"))
    assert type(value) is dict
    assert value == {CBORTag(6000, (1, 2)): 1}


def test_set() -> None:
    payload = unhexlify("d9010283616361626161")
    value = loads(payload)
    assert type(value) is set
    assert value == {"a", "b", "c"}


@pytest.mark.parametrize("immutable", [False, True], ids=["mutable", "immutable"])
def test_set_non_array(immutable: bool) -> None:
    # tag 258 enclosing the text string "abc" instead of an array
    with pytest.raises(
        CBORDecodeError, match="error decoding set: input value must be an array, not <class "
    ):
        loads(unhexlify("d9010263616263"), immutable=immutable)


@pytest.mark.parametrize(
    "payload, expected",
    [
        ("a1a1616161626163", {frozendict({"a": "b"}): "c"}),
        (
            "a1a1a10101a1666e6573746564f5a1666e6573746564f4",
            {frozendict({frozendict({1: 1}): frozendict({"nested": True})}): {"nested": False}},
        ),
        ("a182010203", {(1, 2): 3}),
        ("a1d901028301020304", {frozenset({1, 2, 3}): 4}),
        ("a17f657374726561646d696e67ff01", {"streaming": 1}),
        ("d9010282d90102820102d90102820304", {frozenset({1, 2}), frozenset({3, 4})}),
    ],
)
def test_immutable_keys(payload: str, expected: object) -> None:
    value = loads(unhexlify(payload))
    assert value == expected


# Corrupted or invalid data checks


def test_huge_truncated_array(will_overflow: bytes) -> None:
    with pytest.raises(CBORDecodeError):
        loads(unhexlify("9b") + will_overflow)


def test_huge_truncated_string() -> None:
    huge_index = struct.pack("Q", sys.maxsize + 1)
    with pytest.raises((CBORDecodeError, MemoryError)):
        loads(unhexlify("7b") + huge_index + unhexlify("70717273"))


@pytest.mark.parametrize(
    "dtype_prefix", [pytest.param("7B", id="string"), pytest.param("5b", id="bytes")]
)
def test_huge_truncated_data(dtype_prefix: str, will_overflow: bytes) -> None:
    with pytest.raises((CBORDecodeError, MemoryError)):
        loads(unhexlify(dtype_prefix) + will_overflow)


@pytest.mark.parametrize(
    "tag_dtype", [pytest.param("7F7B", id="string"), pytest.param("5f5B", id="bytes")]
)
def test_huge_truncated_indefinite_data(tag_dtype: str, will_overflow: bytes) -> None:
    huge_index = struct.pack("Q", sys.maxsize + 1)
    with pytest.raises((CBORDecodeError, MemoryError)):
        loads(unhexlify(tag_dtype) + huge_index + unhexlify("70717273ff"))


@pytest.mark.parametrize(
    "data",
    [
        pytest.param("7f61777f6177ffff", id="string"),
        pytest.param("5f41775f4177ffff", id="bytes"),
    ],
)
def test_embedded_indefinite_data(data: str) -> None:
    with pytest.raises(CBORDecodeError):
        loads(unhexlify(data))


@pytest.mark.parametrize(
    "data", [pytest.param("7f01ff", id="string"), pytest.param("5f01ff", id="bytes")]
)
def test_invalid_indefinite_data_item(data: str) -> None:
    with pytest.raises(CBORDecodeError):
        loads(unhexlify(data))


@pytest.mark.parametrize(
    "data",
    [
        pytest.param("7f7bff0000000000000471717272ff", id="string"),
        pytest.param("5f5bff0000000000000471717272ff", id="bytes"),
    ],
)
def test_indefinite_overflow(data: str) -> None:
    with pytest.raises(CBORDecodeError):
        loads(unhexlify(data))


def test_invalid_cbor() -> None:
    with pytest.raises(CBORDecodeError):
        loads(
            unhexlify(
                "c788370016b8965bdb2074bff82e5a20e09bec21f8406e86442b87ec3ff245b70a47624dc9cdc682"
                "4b2a4c52e95ec9d6b0534b71c2b49e4bf9031500cee6869979c297bb5a8b381e98db714108415e5c"
                "50db78974c271579b01633a3ef6271be5c225eb2"
            )
        )


@pytest.mark.parametrize(
    "data, expected",
    [("fc", "1c"), ("fd", "1d"), ("fe", "1e")],
)
def test_reserved_special_tags(data: str, expected: str) -> None:
    with pytest.raises(
        CBORDecodeError, match=f"undefined reserved major type 7 subtype 0x{expected}"
    ):
        loads(unhexlify(data))


@pytest.mark.parametrize(
    "data, expected, typename",
    [("c400", "4", "decimal fraction"), ("c500", "5", "bigfloat")],
)
def test_decimal_payload_unpacking(data: str, expected: str, typename: str) -> None:
    with pytest.raises(CBORDecodeError, match=f"error decoding {typename}") as exc_info:
        loads(unhexlify(data))

    assert isinstance(exc_info.value.__cause__, TypeError)
    assert str(exc_info.value.__cause__) == "input value must be an array"


@pytest.mark.parametrize(
    "payload",
    [
        pytest.param(
            unhexlify("41"),
            id="bytestring",
        ),
        pytest.param(
            unhexlify("61"),
            id="unicode",
        ),
    ],
)
def test_oversized_read(payload: bytes, tmp_path: Path) -> None:
    with pytest.raises(CBORDecodeEOF, match="premature end of stream"):
        dummy_path = tmp_path / "testdata"
        dummy_path.write_bytes(payload)
        with dummy_path.open("rb") as f:
            load(f)


class TestDecoderReuse:
    """
    Tests for correct behavior when reusing CBORDecoder instances.
    """

    def test_decoder_reuse_resets_shared_refs(self) -> None:
        """
        Shared references should be scoped to a single decode operation,
        not persist across multiple decodes on the same decoder instance.
        """
        # Message with shareable tag (28)
        msg1 = dumps(CBORTag(28, "first_value"))

        # Message with sharedref tag (29) referencing index 0
        msg2 = dumps(CBORTag(29, 0))

        # Reuse decoder across messages
        decoder = CBORDecoder(BytesIO(msg1))
        result1 = decoder.decode()
        assert result1 == "first_value"

        # Second decode should fail - sharedref(0) doesn't exist in this context
        decoder.fp = BytesIO(msg2)
        with pytest.raises(CBORDecodeError, match="shared reference"):
            decoder.decode()

    def test_shared_refs_within_single_decode(self) -> None:
        """
        Shared references must work correctly within a single decode operation.

        Note: This tests non-cyclic sibling references [shareable(x), sharedref(0)],
        which is a different pattern from test_cyclic_array/test_cyclic_map that
        test self-referencing structures like shareable([sharedref(0)]).
        """
        # [shareable("hello"), sharedref(0)] -> ["hello", "hello"]
        data = unhexlify(
            "82"  # array(2)
            "d81c"  # tag(28) shareable
            "65"  # text(5)
            "68656c6c6f"  # "hello"
            "d81d"  # tag(29) sharedref
            "00"  # unsigned(0)
        )

        result = loads(data)
        assert result == ["hello", "hello"]
        assert result[0] is result[1]  # Same object reference


def test_str_errors_valid_utf8_unchanged() -> None:
    payload = b"\x78\x19Hello \xc3\xbcnicode \xe6\xb0\xb4 world!"
    result_strict = loads(payload, str_errors="strict")
    result_replace = loads(payload, str_errors="replace")
    assert result_strict == result_replace
    assert result_strict == "Hello \u00fcnicode \u6c34 world!"


@pytest.mark.parametrize("length", [255, 256, 257])
def test_string_stack_threshold_boundary(length: int) -> None:
    """Test stack (<=256) vs heap (>256) allocation boundary."""
    test_string = "a" * length
    if length < 24:
        payload = bytes([0x60 + length])
    elif length < 256:
        payload = b"\x78" + bytes([length])
    else:
        payload = b"\x79" + struct.pack(">H", length)

    payload += test_string.encode("utf-8")
    assert loads(payload) == test_string


def test_override_semantic_decoder() -> None:
    def date_decoder(value: int, immutable: bool) -> datetime:
        assert value == 1363896240
        return datetime(2026, 2, 18)

    payload = unhexlify("c11a514b67b0")  # datetime(2013, 3, 21, 20, 4, 0, tzinfo=timezone.utc)
    assert loads(payload, semantic_decoders={1: date_decoder}) == datetime(2026, 2, 18)


@pytest.mark.parametrize(
    "input_type",
    [
        pytest.param(bytes, id="bytes"),
        pytest.param(bytearray, id="bytearray"),
        pytest.param(memoryview, id="memoryview"),
    ],
)
def test_loads_buffer_input(input_type: type) -> None:
    payload = unhexlify("82010a")
    assert loads(input_type(payload)) == [1, 10]


@pytest.mark.parametrize(
    "data",
    [
        pytest.param([b"x" * 4096], id="read"),
        pytest.param([b"x" * 4089, [b"x" * 4096]], id="read_exact"),
    ],
)
def test_load_exceeds_buffer_size(data: object) -> None:
    """Regression test for #304."""
    payload = dumps(data)
    buf = BytesIO(payload)
    assert load(buf) == data


def test_load_buffer_truncation() -> None:
    """
    With read_size=4096, load() will request more bytes than are currently
    available in the internal buffer (requesting 8 bytes while only 6 remain),
    triggering buffer truncation/extension.
    """
    data = [3.14] * 455
    payload = dumps(data)
    buf = BytesIO(payload)
    assert load(buf, read_size=4096) == data
