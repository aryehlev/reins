"""The JSON layer: strict parsing, canonical form, serde text, Rust quoting."""

from __future__ import annotations

import hashlib
from pathlib import Path

import pytest

from reins import _json


def test_canonical_form_sorts_members_and_escapes_minimally():
    text = '{"b": [1, true, null], "a": "é\\n\\u0001", "｡": 1, "\U0001f600": 2, "c": {"z": 1, "y": 2}}'
    assert _json.canonical(_json.loads(text)) == (
        '{"a":"é\\n\\u0001","b":[1,true,null],"c":{"y":2,"z":1},"\U0001f600":2,"｡":1}'
    )


@pytest.mark.parametrize(
    "value,want",
    [
        (1.5, "1.5"),
        (-0.25, "-0.25"),
        (1e21, "1e+21"),
        (1e20, "100000000000000000000"),
        (1e-7, "1e-7"),
        (0.000001, "0.000001"),
        (123.456, "123.456"),
        (5e-324, "5e-324"),
        (1.7976931348623157e308, "1.7976931348623157e+308"),
        (4.5, "4.5"),
        (2.0, "2"),
    ],
)
def test_numbers_are_written_as_ecmascript_writes_them(value, want):
    assert _json.es_number(value) == want


@pytest.mark.parametrize(
    "text,want",
    [
        ("[0.0031,640,-3]", "[0.0031,640,-3]"),
        ("[2.0, 1e2, -0, 18446744073709551615]", "[2,100,0,18446744073709551615]"),
        ("[-9223372036854775808, 1E-7, 100e-2]", "[-9223372036854775808,1e-7,1]"),
        ("[18446744073709551616]", "[18446744073709552000]"),
        ('{"x": "\\u007f\\u2028<&>", "": 0}', '{"":0,"x":"\u007f\u2028<&>"}'),
    ],
)
def test_canonical_numbers(text, want):
    assert _json.canonical(_json.loads(text)) == want


def test_args_hash_of_the_specification_example():
    want = "sha256:" + hashlib.sha256(b'{"patch_ref":"diff_21"}').hexdigest()
    assert _json.args_hash({"patch_ref": "diff_21"}) == want
    assert want == "sha256:41012274788a149f203b21768d52ece6d5a65936c5ffc668ba8d4ce60267094f"


@pytest.mark.parametrize(
    "line",
    [
        b'"just a string"',
        b'\xef\xbb\xbf{"v":1}',
        b'{"a":"\xe9"}',
        b'{"v":1,"id":"a"} {"v":1,"id":"b"}',
        b'{"a":1,"a":2}',
        b'{"a":{"b":1,"b":1}}',
        b'{"a":NaN}',
        b'{"a":Infinity}',
        b'{"a":-Infinity}',
        b"{'a':1}",
        b"[1,2]",
        b'{"a":1,}',
        b'{"a":"x',
        b'{"a":"\t"}',
        b"",
        b"   ",
        b'{"a":1e400}',
    ],
)
def test_strict_parsing_rejects(line):
    with pytest.raises(_json.Malformed):
        _json.parse_line(line)


def test_strict_parsing_accepts():
    value = _json.parse_line('{"v":1,"n":12345678901234567890,"s":"\\u00e9\\ud83d\\ude00","a":[{}]}\r'.encode())
    assert value["n"] == 12345678901234567890
    assert value["s"] == "é😀"
    assert _json.unpaired_surrogate(value) is None
    assert _json.blank(b"  \t\r") and not _json.blank(b" x ")
    with pytest.raises(_json.Malformed):
        _json.parse_strict(b" " * (_json.MAX_LINE + 1))


def test_unpaired_surrogates_are_found_by_path():
    value = _json.parse_line(b'{"v":1,"id":"a","params":{"x":["ok","\\ud800"]}}')
    assert _json.unpaired_surrogate(value) == "/params/x/1"
    value = _json.parse_line(b'{"v":1,"id":"a","params":{"\\udc00/~":1}}')
    assert _json.unpaired_surrogate(value) == "/params/\udc00~1~0"
    with pytest.raises(ValueError, match="unpaired surrogate"):
        _json.dumps({"x": "\ud800"})


def test_equality():
    for a, b in [("1", "1.0"), ('{"a":[1,{"b":null}]}', '{"a":[1e0,{"b":null}]}'), ('"é"', '"é"')]:
        assert _json.equal(_json.loads(a), _json.loads(b)), (a, b)
    for a, b in [("1", '"1"'), ('{"a":1}', '{"a":1,"b":2}'), ("[1,2]", "[2,1]"), ('"é"', '"e\u0301"'), ("1", "true"), ("0", "false")]:
        assert not _json.equal(_json.loads(a), _json.loads(b)), (a, b)


def test_serde_numbers_match_the_rust_implementation():
    inputs = (
        "1.2345e30,1e16,1e15,123456789012345.6,1234567890123456.7,12345678901234567.0,0.0001,0.00001,0.000001,"
        "1.25e-5,-0,-0.0,0.0,5e-324,1.7976931348623157e308,18446744073709551615,18446744073709551616,"
        "-9223372036854775808,-9223372036854775809,2.5,100.0,1e0,0.1,1e-5,9007199254740993,1.0,1e21,1.5e-7,"
        "100000000000000000000"
    ).split(",")
    outputs = (
        "1.2345e+30,1e+16,1000000000000000.0,123456789012345.6,1234567890123456.8,1.2345678901234568e+16,0.0001,"
        "0.00001,1e-6,0.0000125,-0.0,-0.0,0.0,5e-324,1.7976931348623157e+308,18446744073709551615,"
        "1.8446744073709552e+19,-9223372036854775808,-9.223372036854776e+18,2.5,100.0,1.0,0.1,0.00001,"
        "9007199254740993,1.0,1e+21,1.5e-7,1e+20"
    ).split(",")
    for text, want in zip(inputs, outputs):
        assert _json.serde_number(_json.loads(text)) == want, text
    value = _json.loads('{"b":"\\u0001\\u007fé \\"\\\\\\n","a":[true,null,{"z":1,"Z":2.50}]}')
    assert _json.serde_text(value) == '{"a":[true,null,{"Z":2.5,"z":1}],"b":"\\u0001\u007fé \\"\\\\\\n"}'


def test_quote():
    assert _json.quote("a\"b\\\n\t\r\x00'~\x7f\x1f") == '"a\\"b\\\\\\n\\t\\r\\0\'~\\u{7f}\\u{1f}"'
    # Everything outside ASCII is escaped, so no Unicode table decides.
    assert _json.quote("é\uff9e\U0001F3FB\ud800") == '"\\u{e9}\\u{ff9e}\\u{1f3fb}\\u{d800}"'


def test_lines_up_to_16_mib_with_their_line_feed():
    from reins import _peer

    limit = _json.MAX_LINE
    assert limit == 16 * 1024 * 1024
    longest = b"x" * (limit - 1)
    # Fed in pieces that split the line anywhere, the longest line is one line; one byte more is too long,
    # and the splitter carries on with the next line.
    splitter = _peer.LineSplitter()
    out: list = []
    stream = longest + b"\n" + b"y" * limit + b"\n" + b"{}\r\n" + b"tail"
    for start in range(0, len(stream), 1 << 20):
        out += splitter.feed(stream[start:start + (1 << 20)])
    out += splitter.finish()
    assert len(out) == 4
    assert out[0] == longest and out[1] is _peer.TOO_LONG and out[2] == b"{}\r" and out[3] == b"tail"
    # A line without its line feed at the end of the stream is too long at the limit.
    splitter = _peer.LineSplitter()
    assert splitter.feed(b"z" * limit) == [] and splitter.finish() == [_peer.TOO_LONG]

    # The encoder refuses a message whose line would be longer than that.
    fits = {"s": "a" * (limit - len(b'{"s":""}\n'))}
    assert len(_peer.encode_line(fits)) == limit
    with pytest.raises(Exception) as failure:
        _peer.encode_line({"s": fits["s"] + "a"})
    assert getattr(failure.value, "code", None) == "invalid_message"
    assert "larger content travels as an artifact" in str(failure.value)


def _bound_arguments(value, found):
    """Every object with an object ``args`` and a string ``args_hash`` in value."""
    if isinstance(value, dict):
        if isinstance(value.get("args"), dict) and isinstance(value.get("args_hash"), str):
            found.append(value)
        for member in value.values():
            _bound_arguments(member, found)
    elif isinstance(value, list):
        for item in value:
            _bound_arguments(item, found)
    return found


def test_args_hash_of_the_hashed_fixtures():
    # protocol/README.md section 14: the fixtures <name>-hashed.json carry the real digest of their args.
    root = Path(__file__).resolve().parents[3] / "protocol" / "fixtures" / "valid"
    fixtures = sorted(root.rglob("*-hashed.json"))
    assert len(fixtures) >= 7
    for path in fixtures:
        bound = _bound_arguments(_json.loads(path.read_bytes()), [])
        assert bound, path
        for item in bound:
            assert _json.args_hash(item["args"]) == item["args_hash"], path
