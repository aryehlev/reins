// The JSON layer: strict parsing (duplicate members, unpaired surrogates, lines over the limit, depth),
// numbers kept exactly, the RFC 8785 form with its digests, and the text that serde_json writes.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import {
  JsonNumber,
  MAX_LINE,
  MalformedError,
  argsHash,
  blank,
  canonical,
  esNumber,
  jsonEqual,
  parseMessage,
  parseTree,
  quote,
  serdeNumber,
  serdeText,
  stringify,
  toPlain,
  toTree,
  utf8Length,
} from "../src/json.ts";
import { haveProtocol, protocolDir } from "./paths.ts";

const bytes = (text: string) => new TextEncoder().encode(text);

describe("strict parsing", () => {
  test("rejects what is not one well-formed object", () => {
    const lines: (string | Uint8Array)[] = [
      `"just a string"`,
      Uint8Array.of(0xef, 0xbb, 0xbf, ...bytes(`{"v":1}`)),
      Uint8Array.of(...bytes(`{"a":"`), 0xe9, ...bytes(`"}`)),
      `{"v":1,"id":"a"} {"v":1,"id":"b"}`,
      `{"a":1,"a":2}`,
      `{"a":{"b":1,"b":1}}`,
      `{"a":NaN}`,
      `{'a':1}`,
      `[1,2]`,
      `{"a":1,}`,
      `[1,]`,
      `{"a":"x`,
      `{"a":"\t"}`,
      `{"a":01}`,
      `{"a":1.}`,
      `{"a":-}`,
      `{"a":"\\x"}`,
      `{"a":"\\u12"}`,
      `{"a" 1}`,
      `{"a":tru}`,
      ``,
      `   `,
      "\ufeff{}",
    ];
    for (const line of lines) {
      assert.throws(() => parseMessage(line), MalformedError, `${typeof line === "string" ? line : "bytes"}`);
    }
  });

  test("keeps numbers as written and decodes escapes", () => {
    const { message } = parseMessage(`{"v":1,"n":12345678901234567890,"s":"\\u00e9\\ud83d\\ude00","a":[{}],"f":1.50}`);
    assert.ok(message["n"] instanceof JsonNumber);
    assert.equal((message["n"] as JsonNumber).text, "12345678901234567890");
    assert.equal((message["f"] as JsonNumber).text, "1.50");
    assert.equal(message["s"], "é😀");
    assert.ok(blank("  \t\r") && !blank(" x "));
    assert.throws(() => parseTree(" ".repeat(MAX_LINE + 1)), MalformedError);
    assert.throws(() => parseTree(new Uint8Array(MAX_LINE + 1).fill(0x20)), MalformedError);
  });

  test("a member named __proto__ is an ordinary member", () => {
    const { message } = parseMessage(`{"__proto__":{"polluted":true},"x":1}`);
    assert.deepEqual(Object.keys(message), ["__proto__", "x"]);
    const plain = toPlain(message) as Record<string, unknown>;
    assert.equal(Object.getPrototypeOf(plain), Object.prototype);
    assert.deepEqual(Object.keys(plain), ["__proto__", "x"]);
    assert.equal(({} as Record<string, unknown>)["polluted"], undefined);
    assert.equal(stringify(plain), `{"__proto__":{"polluted":true},"x":1}`);
  });

  test("an unpaired surrogate escape is well-formed but reported with its path", () => {
    assert.equal(parseMessage(`{"a":"\\ud83d\\ude00"}`).surrogate, undefined);
    assert.equal(parseMessage(`{"a":{"b":["x","\\ud83d"]}}`).surrogate, "/a/b/1");
    assert.equal(parseMessage(`{"a":{"\\udc00":1}}`).surrogate, "/a");
    assert.equal(parseMessage(`{"a/~":"\\udc00x"}`).surrogate, "/a~1~0");
    // Only the first one is reported.
    assert.equal(parseMessage(`{"a":"\\ud800","b":"\\ud800"}`).surrogate, "/a");
  });

  test("nesting is bounded", () => {
    assert.doesNotThrow(() => parseTree("[".repeat(500) + "]".repeat(500)));
    assert.throws(() => parseTree("[".repeat(5000) + "]".repeat(5000)), MalformedError);
  });
});

describe("plain values", () => {
  test("numbers become doubles, big integers bigints", () => {
    const plain = toPlain(
      parseTree(`[1, 1.0, -0, 9007199254740993, -9223372036854775808, 18446744073709551615, 18446744073709551616, 1e400, 0.1]`).value,
    ) as unknown[];
    assert.deepEqual(plain.slice(0, 2), [1, 1]);
    assert.ok(Object.is(plain[2], -0));
    assert.equal(plain[3], 9007199254740993n);
    assert.equal(plain[4], -9223372036854775808n);
    assert.equal(plain[5], 18446744073709551615n);
    assert.equal(plain[6], 18446744073709551616);
    assert.equal(plain[7], Infinity);
    assert.equal(plain[8], 0.1);
  });

  test("writing keeps bigints and JsonNumbers and refuses what JSON cannot hold", () => {
    assert.equal(stringify({ a: 1n << 70n, b: new JsonNumber("1.0"), c: undefined, d: [undefined, () => 1], e: new Date(0) }),
      `{"a":1180591620717411303424,"b":1.0,"d":[null,null],"e":"1970-01-01T00:00:00.000Z"}`);
    assert.equal(stringify(undefined), "null");
    assert.equal(stringify("é\u2028\u0001"), `"é\u2028\\u0001"`);
    assert.throws(() => stringify({ a: NaN }), /a: NaN is not a JSON number/);
    assert.throws(() => stringify([Infinity]), TypeError);
    assert.throws(() => stringify({ s: "\ud800" }), /unpaired surrogate/);
    const cyclic: Record<string, unknown> = {};
    cyclic["self"] = cyclic;
    assert.throws(() => stringify(cyclic), /cyclic/);
    const shared = { x: 1 };
    assert.equal(stringify([shared, shared]), `[{"x":1},{"x":1}]`);
    assert.throws(() => new JsonNumber("01"), TypeError);
    assert.throws(() => stringify(Symbol("x")), TypeError);
  });
});

// The vectors of reins-core's hash tests (core/src/hash.rs) and of the Go binding.
describe("canonical form", () => {
  test("sorts members by UTF-16 code units and escapes minimally", () => {
    const input = `{"b": [1, true, null], "a": "é\\n\\u0001", "｡": 1, "😀": 2, "c": {"z": 1, "y": 2}}`;
    assert.equal(canonical(parseTree(input).value), `{"a":"é\\n\\u0001","b":[1,true,null],"c":{"y":2,"z":1},"😀":2,"｡":1}`);
  });

  test("numbers are written as ECMAScript writes them", () => {
    const vectors: [number, string][] = [
      [1.5, "1.5"], [-0.25, "-0.25"], [1e21, "1e+21"], [1e20, "100000000000000000000"], [1e-7, "1e-7"],
      [0.000001, "0.000001"], [123.456, "123.456"], [5e-324, "5e-324"], [1.7976931348623157e308, "1.7976931348623157e+308"],
      [4.5, "4.5"], [2.0, "2"],
    ];
    for (const [value, want] of vectors) assert.equal(esNumber(value), want);
    const texts: [string, string][] = [
      ["[0.0031,640,-3]", "[0.0031,640,-3]"],
      ["[2.0, 1e2, -0, 18446744073709551615]", "[2,100,0,18446744073709551615]"],
      ["[-9223372036854775808, 1E-7, 100e-2]", "[-9223372036854775808,1e-7,1]"],
      ["[18446744073709551616]", "[18446744073709552000]"],
      [`{"x": "\\u007f\\u2028<&>", "": 0}`, `{"":0,"x":"\u007f\u2028<&>"}`],
    ];
    for (const [input, want] of texts) assert.equal(canonical(parseTree(input).value), want, input);
    // Ordinary values: doubles as ECMAScript writes them, bigints exactly.
    assert.equal(canonical({ b: 2 ** 64, a: 18446744073709551615n, c: -0 }), `{"a":18446744073709551615,"b":18446744073709552000,"c":0}`);
  });

  test("args_hash of the specification's example", () => {
    const want = "sha256:" + createHash("sha256").update(`{"patch_ref":"diff_21"}`).digest("hex");
    assert.equal(argsHash(parseTree(`{"patch_ref": "diff_21"}`).value), want);
    assert.equal(argsHash({ patch_ref: "diff_21" }), want);
  });
});

describe("equality", () => {
  test("numbers by value, objects by members", () => {
    for (const [a, b] of [["1", "1.0"], [`{"a":[1,{"b":null}]}`, `{"a":[1e0,{"b":null}]}`], [`"é"`, `"\\u00e9"`], ["100", "1e2"], ["-0", "0.0"], ["0.1", "1e-1"]]) {
      assert.ok(jsonEqual(parseTree(a!).value, parseTree(b!).value), `${a} = ${b}`);
    }
    for (const [a, b] of [["1", `"1"`], [`{"a":1}`, `{"a":1,"b":2}`], ["[1,2]", "[2,1]"], [`"é"`, `"e\\u0301"`], ["12345678901234567890", "12345678901234567891"]]) {
      assert.ok(!jsonEqual(parseTree(a!).value, parseTree(b!).value), `${a} != ${b}`);
    }
    assert.ok(jsonEqual(parseTree("12345678901234567890").value, 12345678901234567890n));
    assert.ok(jsonEqual(toTree({ a: [1, "x"] }), { a: [1.0, "x"] }));
  });
});

// The numbers as serde_json writes them after parsing them (recorded from the Rust reference
// implementation; the same vectors as the Go binding's).
describe("serde text", () => {
  test("numbers match the Rust implementation", () => {
    const inputs = ("1.2345e30,1e16,1e15,123456789012345.6,1234567890123456.7,12345678901234567.0,0.0001,0.00001,0.000001," +
      "1.25e-5,-0,-0.0,0.0,5e-324,1.7976931348623157e308,18446744073709551615,18446744073709551616," +
      "-9223372036854775808,-9223372036854775809,2.5,100.0,1e0,0.1,1e-5,9007199254740993,1.0,1e21,1.5e-7,100000000000000000000").split(",");
    const outputs = ("1.2345e+30,1e+16,1000000000000000.0,123456789012345.6,1234567890123456.8,1.2345678901234568e+16,0.0001," +
      "0.00001,1e-6,0.0000125,-0.0,-0.0,0.0,5e-324,1.7976931348623157e+308,18446744073709551615," +
      "1.8446744073709552e+19,-9223372036854775808,-9.223372036854776e+18,2.5,100.0,1.0,0.1,0.00001," +
      "9007199254740993,1.0,1e+21,1.5e-7,1e+20").split(",");
    inputs.forEach((input, index) => assert.equal(serdeNumber(input), outputs[index], input));
  });

  test("members sorted by UTF-8 bytes, minimal escapes", () => {
    const value = parseTree(`{"b":"\\u0001\\u007fé \\"\\\\\\n","a":[true,null,{"z":1,"Z":2.50}],"😀":1,"｡":2}`).value;
    assert.equal(serdeText(value), `{"a":[true,null,{"Z":2.5,"z":1}],"b":"\\u0001\u007fé \\"\\\\\\n","｡":2,"😀":1}`);
    assert.equal(utf8Length("aé€😀"), 1 + 2 + 3 + 4);
  });

  test("the quoting of the messages", () => {
    assert.equal(quote("a\"b\\\n\t\r\x00'~\x7f\x1f"), `"a\\"b\\\\\\n\\t\\r\\0'~\\u{7f}\\u{1f}"`);
    // Everything outside ASCII is escaped, so no Unicode table decides.
    assert.equal(quote("é\uff9e\u{1F3FB}\ud800"), `"\\u{e9}\\u{ff9e}\\u{1f3fb}\\u{d800}"`);
    assert.equal(quote("tab\there ok"), `"tab\\there ok"`);
  });
});

describe("args_hash against the protocol's fixtures", () => {
  // protocol/README.md section 14: the fixtures <name>-hashed.json carry the real digest of their args.
  test("every *-hashed.json fixture", { skip: haveProtocol ? false : "protocol/ is not available" }, () => {
    const fixtures = readdirSync(join(protocolDir, "fixtures", "valid"), { recursive: true, encoding: "utf8" })
      .filter((name) => name.endsWith("-hashed.json"))
      .sort();
    assert.ok(fixtures.length >= 7, fixtures.join(", "));
    for (const name of fixtures) {
      const bound: { args: unknown; args_hash: string }[] = [];
      const visit = (value: unknown): void => {
        if (Array.isArray(value)) value.forEach(visit);
        else if (value !== null && typeof value === "object") {
          const members = value as Record<string, unknown>;
          if (members["args"] !== null && typeof members["args"] === "object" && !Array.isArray(members["args"]) && typeof members["args_hash"] === "string") {
            bound.push({ args: members["args"], args_hash: members["args_hash"] });
          }
          Object.values(members).forEach(visit);
        }
      };
      visit(parseTree(readFileSync(join(protocolDir, "fixtures", "valid", name))));
      assert.ok(bound.length > 0, name);
      for (const item of bound) assert.equal(argsHash(item.args), item.args_hash, name);
    }
  });
});
