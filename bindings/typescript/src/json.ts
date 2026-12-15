// JSON for the protocol: the strict parse of one line (section 2.1 of the specification), the
// writers of the wire form, of the RFC 8785 canonical form that `args_hash` is computed over
// (section 10.4) and of the text serde_json writes (which script controllers measure their
// journal by), and JSON value equality.
//
// Parsing keeps every number as it was written (a JsonNumber), so that nothing is lost between
// reading a value and writing it back; `toPlain` turns such a tree into ordinary JavaScript
// values for callers.

import { createHash } from "node:crypto";

/** The longest line the protocol allows, line feed included (section 2.1). */
export const MAX_LINE = 16 * 1024 * 1024;

/** The deepest nesting a parsed or written value may have. */
export const MAX_DEPTH = 1000;

const NUMBER_TEXT = /^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$/;

/**
 * A JSON number as it is written, kept exactly: `new JsonNumber("1.0")` is written as `1.0`, and
 * `new JsonNumber("12345678901234567890")` keeps all its digits. Values passed to the binding may
 * hold JsonNumbers wherever a number is allowed.
 */
export class JsonNumber {
  /** The literal, which is a valid JSON number. */
  readonly text: string;

  constructor(text: string) {
    if (typeof text !== "string" || !NUMBER_TEXT.test(text)) {
      throw new TypeError(`${JSON.stringify(String(text))} is not a JSON number`);
    }
    this.text = text;
  }

  /** Whether the literal has neither a fraction nor an exponent. */
  get integerLiteral(): boolean {
    return !/[.eE]/.test(this.text);
  }

  /** The nearest double. */
  valueOf(): number {
    return Number(this.text);
  }

  toString(): string {
    return this.text;
  }
}

/**
 * A JSON value as the binding hands it out: numbers are doubles, except integers outside the
 * safe range of a double that fit 64 bits, which are bigints so that they keep every digit.
 */
export type JsonValue = null | boolean | number | bigint | string | JsonValue[] | JsonObject;

/** A JSON object as the binding hands it out. */
export interface JsonObject {
  [key: string]: JsonValue;
}

/**
 * A lossless JSON tree: numbers are JsonNumbers, objects have no prototype (so that a member
 * named `__proto__` is an ordinary member).
 */
export type Tree = null | boolean | string | JsonNumber | Tree[] | TreeObject;

/** An object of a lossless tree. */
export interface TreeObject {
  [key: string]: Tree;
}

/** A line or text that is not well-formed JSON (section 2.1). */
export class MalformedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "MalformedError";
  }
}

/** The result of a strict parse. */
export interface Parsed {
  value: Tree;
  /**
   * The JSON Pointer of the first string spelled with an unpaired surrogate escape (of the
   * object, when the escape is in a member name), or undefined. Such a text is well-formed, but
   * its message is invalid (section 2.6).
   */
  surrogate: string | undefined;
}

const fatalDecoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

/** Whether a line is empty or holds only JSON whitespace; such a line is ignored. */
export function blank(line: string | Uint8Array): boolean {
  for (let index = 0; index < line.length; index++) {
    const unit = typeof line === "string" ? line.charCodeAt(index) : line[index];
    if (unit !== 0x20 && unit !== 0x09 && unit !== 0x0a && unit !== 0x0d) return false;
  }
  return true;
}

/**
 * Parses one JSON text strictly: valid UTF-8 without a byte order mark, at most `limit` bytes,
 * nothing but whitespace after the value, no member name twice in one object, at most MAX_DEPTH
 * levels. Every failure is a MalformedError.
 */
export function parseTree(input: string | Uint8Array, limit: number = MAX_LINE): Parsed {
  let text: string;
  if (typeof input === "string") {
    if (input.length > limit || (input.length * 3 > limit && utf8Length(input) > limit)) {
      throw new MalformedError(`the text is longer than ${limit} bytes`);
    }
    if (input.charCodeAt(0) === 0xfeff) throw new MalformedError("the text starts with a byte order mark");
    if (!input.isWellFormed()) throw new MalformedError("the text is not valid Unicode");
    text = input;
  } else {
    if (input.length > limit) throw new MalformedError(`the line is longer than ${limit} bytes`);
    if (input[0] === 0xef && input[1] === 0xbb && input[2] === 0xbf) {
      throw new MalformedError("the line starts with a byte order mark");
    }
    try {
      text = fatalDecoder.decode(input);
    } catch {
      throw new MalformedError("the line is not valid UTF-8");
    }
  }
  return new Parser(text).parse();
}

/** Parses one protocol line: a strict JSON text that is an object. */
export function parseMessage(line: string | Uint8Array): { message: TreeObject; surrogate: string | undefined } {
  const parsed = parseTree(line);
  if (!isTreeObject(parsed.value)) {
    throw new MalformedError(`the line is a JSON ${kind(parsed.value)}, not an object`);
  }
  return { message: parsed.value, surrogate: parsed.surrogate };
}

const WHITESPACE = /[ \t\n\r]*/y;
const NUMBER = /-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?/y;
const PLAIN = /[^"\\\u0000-\u001f]*/y;

class Parser {
  private index = 0;
  private surrogate: string | undefined;
  private readonly text: string;

  constructor(text: string) {
    this.text = text;
  }

  parse(): Parsed {
    this.space();
    if (this.index >= this.text.length) throw new MalformedError("the text holds no JSON value");
    const value = this.value("", 0);
    this.space();
    if (this.index < this.text.length) {
      throw new MalformedError(`unexpected ${this.describe()} after the JSON value`);
    }
    return { value, surrogate: this.surrogate };
  }

  private fail(what: string): never {
    throw new MalformedError(`${what} at character ${this.index}`);
  }

  private describe(): string {
    if (this.index >= this.text.length) return "end of text";
    return JSON.stringify(String.fromCodePoint(this.text.codePointAt(this.index)!));
  }

  private space(): void {
    WHITESPACE.lastIndex = this.index;
    WHITESPACE.test(this.text);
    this.index = WHITESPACE.lastIndex;
  }

  private value(path: string, depth: number): Tree {
    if (depth > MAX_DEPTH) this.fail(`the value is nested deeper than ${MAX_DEPTH} levels`);
    const text = this.text;
    const code = text.charCodeAt(this.index);
    switch (code) {
      case 0x7b: // {
        return this.object(path, depth);
      case 0x5b: // [
        return this.array(path, depth);
      case 0x22: // "
        return this.string(path);
      case 0x74: // t
        return this.literal("true", true);
      case 0x66: // f
        return this.literal("false", false);
      case 0x6e: // n
        return this.literal("null", null);
      default: {
        if (code === 0x2d || (code >= 0x30 && code <= 0x39)) {
          NUMBER.lastIndex = this.index;
          const match = NUMBER.exec(text);
          if (match === null) this.fail("a malformed number");
          this.index = NUMBER.lastIndex;
          return new JsonNumber(match[0]);
        }
        return this.fail(`unexpected ${this.describe()}`);
      }
    }
  }

  private literal<T extends Tree>(word: string, value: T): T {
    if (!this.text.startsWith(word, this.index)) this.fail(`unexpected ${this.describe()}`);
    this.index += word.length;
    return value;
  }

  private object(path: string, depth: number): TreeObject {
    const object: TreeObject = Object.create(null);
    this.index++;
    this.space();
    if (this.text.charCodeAt(this.index) === 0x7d) {
      this.index++;
      return object;
    }
    for (;;) {
      if (this.text.charCodeAt(this.index) !== 0x22) this.fail(`expected a member name, found ${this.describe()}`);
      const key = this.string(path);
      if (Object.hasOwn(object, key)) {
        this.fail(`the member ${JSON.stringify(key)} appears twice in one object`);
      }
      this.space();
      if (this.text.charCodeAt(this.index) !== 0x3a) this.fail(`expected ':', found ${this.describe()}`);
      this.index++;
      this.space();
      object[key] = this.value(pointerAppend(path, key), depth + 1);
      this.space();
      const next = this.text.charCodeAt(this.index);
      this.index++;
      if (next === 0x2c) {
        this.space();
        continue;
      }
      if (next === 0x7d) return object;
      this.index--;
      this.fail(`expected ',' or '}', found ${this.describe()}`);
    }
  }

  private array(path: string, depth: number): Tree[] {
    const array: Tree[] = [];
    this.index++;
    this.space();
    if (this.text.charCodeAt(this.index) === 0x5d) {
      this.index++;
      return array;
    }
    for (;;) {
      array.push(this.value(`${path}/${array.length}`, depth + 1));
      this.space();
      const next = this.text.charCodeAt(this.index);
      this.index++;
      if (next === 0x2c) {
        this.space();
        if (this.index >= this.text.length) this.fail("unexpected end of text");
        continue;
      }
      if (next === 0x5d) return array;
      this.index--;
      this.fail(`expected ',' or ']', found ${this.describe()}`);
    }
  }

  // string reads a string at the quote; path is where an unpaired surrogate escape in it is
  // reported (the string itself, or the object of a member name).
  private string(path: string): string {
    const text = this.text;
    this.index++;
    let result = "";
    let escaped = false;
    for (;;) {
      PLAIN.lastIndex = this.index;
      PLAIN.test(text);
      if (PLAIN.lastIndex > this.index) {
        result += text.slice(this.index, PLAIN.lastIndex);
        this.index = PLAIN.lastIndex;
      }
      const code = text.charCodeAt(this.index);
      if (code === 0x22) {
        this.index++;
        break;
      }
      if (code !== 0x5c) {
        if (this.index >= text.length) this.fail("an unterminated string");
        this.fail("a control character in a string");
      }
      escaped = true;
      const escape = text.charCodeAt(this.index + 1);
      switch (escape) {
        case 0x22:
          result += '"';
          break;
        case 0x5c:
          result += "\\";
          break;
        case 0x2f:
          result += "/";
          break;
        case 0x62:
          result += "\b";
          break;
        case 0x66:
          result += "\f";
          break;
        case 0x6e:
          result += "\n";
          break;
        case 0x72:
          result += "\r";
          break;
        case 0x74:
          result += "\t";
          break;
        case 0x75: {
          const hex = text.slice(this.index + 2, this.index + 6);
          if (!/^[0-9a-fA-F]{4}$/.test(hex)) this.fail("a malformed \\u escape");
          result += String.fromCharCode(parseInt(hex, 16));
          this.index += 4;
          break;
        }
        default:
          this.fail("a malformed escape");
      }
      this.index += 2;
    }
    if (escaped && this.surrogate === undefined && !result.isWellFormed()) {
      this.surrogate = path;
    }
    return result;
  }
}

/** Appends a member name or index to a JSON Pointer. */
export function pointerAppend(base: string, segment: string): string {
  return `${base}/${segment.replaceAll("~", "~0").replaceAll("/", "~1")}`;
}

/** Whether a tree value is an object. */
export function isTreeObject(value: unknown): value is TreeObject {
  return typeof value === "object" && value !== null && !Array.isArray(value) && !(value instanceof JsonNumber);
}

/** Names the JSON type of a value, for messages. */
export function kind(value: unknown): string {
  if (value === null || value === undefined) return "null";
  if (Array.isArray(value)) return "array";
  if (value instanceof JsonNumber) return "number";
  switch (typeof value) {
    case "boolean":
      return "boolean";
    case "number":
    case "bigint":
      return "number";
    case "string":
      return "string";
    case "object":
      return "object";
    default:
      return typeof value;
  }
}

const I64_MIN = -(2n ** 63n);
const U64_MAX = 2n ** 64n - 1n;

/**
 * The value of a number literal: a double, or a bigint for an integer literal outside the safe
 * range of a double that fits an i64 or a u64 (such literals keep every digit).
 */
export function numberValue(text: string): number | bigint {
  if (!/[.eE]/.test(text)) {
    const exact = BigInt(text);
    if (exact >= BigInt(Number.MIN_SAFE_INTEGER) && exact <= BigInt(Number.MAX_SAFE_INTEGER)) return Number(text);
    if (exact >= I64_MIN && exact <= U64_MAX) return exact;
  }
  return Number(text);
}

/** Turns a lossless tree into ordinary values (see JsonValue). */
export function toPlain(value: Tree): JsonValue {
  if (value === null || typeof value === "boolean" || typeof value === "string") return value;
  if (value instanceof JsonNumber) return numberValue(value.text);
  if (Array.isArray(value)) return value.map(toPlain);
  const object: JsonObject = {};
  for (const key of Object.keys(value)) {
    setMember(object, key, toPlain(value[key]!));
  }
  return object;
}

/** Sets a member of an ordinary object, `__proto__` included. */
export function setMember(object: Record<string, unknown>, key: string, value: unknown): void {
  if (key === "__proto__") {
    Object.defineProperty(object, key, { value, enumerable: true, writable: true, configurable: true });
  } else {
    object[key] = value;
  }
}

/** The error of a value that cannot be written as JSON. */
export class EncodeError extends TypeError {
  readonly path: string;
  constructor(path: string, reason: string) {
    super(path === "" ? reason : `${path}: ${reason}`);
    this.name = "EncodeError";
    this.path = path;
  }
}

/**
 * Turns a value into a lossless tree, as JSON.stringify would write it: toJSON is honoured,
 * members that are undefined, functions or symbols are left out (array items become null),
 * bigints and JsonNumbers keep their digits. Top-level undefined is null. Non-finite numbers,
 * strings with unpaired surrogates, cycles and values nested deeper than MAX_DEPTH are errors.
 */
export function toTree(value: unknown): Tree {
  return convert(value, "", "", new Set(), 0);
}

function convert(input: unknown, key: string, path: string, ancestors: Set<object>, depth: number): Tree {
  let value = input;
  if (
    value !== null &&
    (typeof value === "object" || typeof value === "bigint") &&
    !(value instanceof JsonNumber) &&
    typeof (value as { toJSON?: unknown }).toJSON === "function"
  ) {
    value = (value as { toJSON(key: string): unknown }).toJSON(key);
  }
  switch (typeof value) {
    case "undefined":
      return null;
    case "boolean":
      return value;
    case "string":
      if (!value.isWellFormed()) throw new EncodeError(path, "the string holds an unpaired surrogate");
      return value;
    case "number":
      if (!Number.isFinite(value)) throw new EncodeError(path, `${value} is not a JSON number`);
      return new JsonNumber(String(value));
    case "bigint":
      return new JsonNumber(value.toString());
    case "function":
    case "symbol":
      throw new EncodeError(path, `a ${typeof value} is not a JSON value`);
  }
  if (value === null) return null;
  if (value instanceof JsonNumber) return value;
  const object = value as object;
  if (depth >= MAX_DEPTH) throw new EncodeError(path, `the value is nested deeper than ${MAX_DEPTH} levels`);
  if (ancestors.has(object)) throw new EncodeError(path, "the value is cyclic");
  ancestors.add(object);
  try {
    if (Array.isArray(object)) {
      const items: Tree[] = [];
      for (let index = 0; index < object.length; index++) {
        const item: unknown = object[index];
        items.push(
          typeof item === "function" || typeof item === "symbol"
            ? null
            : convert(item, String(index), `${path}/${index}`, ancestors, depth + 1),
        );
      }
      return items;
    }
    const result: TreeObject = Object.create(null);
    const record = object as Record<string, unknown>;
    for (const name of Object.keys(record)) {
      const member = record[name];
      if (member === undefined || typeof member === "function" || typeof member === "symbol") continue;
      if (!name.isWellFormed()) throw new EncodeError(path, "a member name holds an unpaired surrogate");
      result[name] = convert(member, name, pointerAppend(path, name), ancestors, depth + 1);
    }
    return result;
  } finally {
    ancestors.delete(object);
  }
}

/** Writes a value (anything toTree accepts) as compact JSON. */
export function stringify(value: unknown): string {
  return writeWire(value instanceof JsonNumber ? value : toTree(value));
}

/** Writes a tree as compact JSON, members in their order. */
export function writeWire(value: Tree): string {
  if (value === null) return "null";
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "string") return JSON.stringify(value);
  if (value instanceof JsonNumber) return value.text;
  if (Array.isArray(value)) {
    let out = "[";
    for (let index = 0; index < value.length; index++) {
      if (index > 0) out += ",";
      out += writeWire(value[index]!);
    }
    return out + "]";
  }
  let out = "{";
  let first = true;
  for (const key of Object.keys(value)) {
    if (!first) out += ",";
    first = false;
    out += JSON.stringify(key) + ":" + writeWire(value[key]!);
  }
  return out + "}";
}

/** The RFC 8785 (JSON Canonicalization Scheme) form of a value, as reins-core writes it. */
export function canonical(value: unknown): string {
  return writeCanonical(value instanceof JsonNumber ? value : toTree(value));
}

function writeCanonical(value: Tree): string {
  if (value === null) return "null";
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "string") return JSON.stringify(value);
  if (value instanceof JsonNumber) return canonicalNumber(value.text);
  if (Array.isArray(value)) return "[" + value.map(writeCanonical).join(",") + "]";
  // The default sort compares UTF-16 code units, which is the order RFC 8785 prescribes.
  const keys = Object.keys(value).sort();
  return "{" + keys.map((key) => JSON.stringify(key) + ":" + writeCanonical(value[key]!)).join(",") + "}";
}

/**
 * Writes a number literal as reins-core's canonical form does: integers that fit 64 bits exactly,
 * every other number as ECMAScript writes the nearest double.
 */
export function canonicalNumber(text: string): string {
  if (!/[.eE]/.test(text)) {
    const exact = BigInt(text);
    if (exact >= I64_MIN && exact <= U64_MAX) return exact.toString();
  }
  return esNumber(Number(text));
}

/** ECMAScript's Number::toString of a double; non-finite values are null. */
export function esNumber(value: number): string {
  if (!Number.isFinite(value)) return "null";
  return String(value);
}

/** `sha256:` and the lowercase hexadecimal SHA-256 of the bytes (or of the UTF-8 of a text). */
export function digest(data: string | Uint8Array): string {
  return "sha256:" + createHash("sha256").update(data).digest("hex");
}

/** The `args_hash` of a value: the digest of its canonical form. */
export function argsHash(value: unknown): string {
  return digest(canonical(value));
}

/**
 * Writes a value the way the Rust reference implementation's serde_json writes it after parsing
 * it: compact; members sorted by their UTF-8 bytes; integer literals that fit an i64 or a u64
 * kept, every other number as the shortest double that round-trips ("1.0", "1e+21", "1.5e-7").
 * Script controllers measure their journal by it exactly as the Rust ones do. Doubles that are
 * safe integers count as integers.
 */
export function serdeText(value: unknown): string {
  return writeSerde(value instanceof JsonNumber ? value : toTree(value));
}

function writeSerde(value: Tree): string {
  if (value === null) return "null";
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "string") return JSON.stringify(value);
  if (value instanceof JsonNumber) return serdeNumber(value.text);
  if (Array.isArray(value)) return "[" + value.map(writeSerde).join(",") + "]";
  const keys = Object.keys(value).sort(compareCodePoints);
  return "{" + keys.map((key) => JSON.stringify(key) + ":" + writeSerde(value[key]!)).join(",") + "}";
}

/** Compares strings by code points, which is the order of their UTF-8 bytes. */
export function compareCodePoints(a: string, b: string): number {
  const length = Math.min(a.length, b.length);
  for (let index = 0; index < length; index++) {
    const x = a.charCodeAt(index);
    const y = b.charCodeAt(index);
    if (x === y) continue;
    // A surrogate (a code point above U+FFFF) sorts after every other BMP code unit.
    const xs = x >= 0xd800 && x <= 0xdfff;
    const ys = y >= 0xd800 && y <= 0xdfff;
    if (xs !== ys) return xs ? 1 : -1;
    return x - y;
  }
  return a.length - b.length;
}

/** How serde_json writes a number literal after parsing it. */
export function serdeNumber(text: string): string {
  if (!/[.eE]/.test(text)) {
    const negative = text.startsWith("-");
    const magnitude = BigInt(negative ? text.slice(1) : text);
    if (magnitude <= U64_MAX) {
      if (!negative) return magnitude.toString();
      if (magnitude === 0n) return "-0.0";
      if (magnitude <= 2n ** 63n) return text;
    }
  }
  return ryu(Number(text));
}

/**
 * Formats a double as serde_json does: the shortest digits that round-trip, in plain notation
 * with ".0" for integers when the decimal exponent allows, otherwise in scientific notation with
 * "e+" or "e-".
 */
export function ryu(input: number): string {
  if (!Number.isFinite(input)) return "null";
  let out = "";
  let value = input;
  if (value < 0 || Object.is(value, -0)) {
    out = "-";
    value = -value;
  }
  if (value === 0) return out + "0.0";
  const [mantissa, exponentText] = value.toExponential().split("e") as [string, string];
  const digits = mantissa.replace(".", "");
  const length = digits.length;
  const kk = Number(exponentText) + 1; // 10^(kk-1) <= value < 10^kk
  const k = kk - length;
  if (k >= 0 && kk <= 16) return out + digits + "0".repeat(k) + ".0";
  if (kk > 0 && kk <= 16) return out + digits.slice(0, kk) + "." + digits.slice(kk);
  if (kk > -5 && kk <= 0) return out + "0." + "0".repeat(-kk) + digits;
  const exponent = kk - 1;
  const suffix = "e" + (exponent >= 0 ? "+" : "") + exponent;
  if (length === 1) return out + digits + suffix;
  return out + digits[0] + "." + digits.slice(1) + suffix;
}

/** The number of bytes of the UTF-8 encoding of a string (an unpaired surrogate counts 3). */
export function utf8Length(text: string): number {
  let bytes = 0;
  for (let index = 0; index < text.length; index++) {
    const unit = text.charCodeAt(index);
    if (unit < 0x80) bytes += 1;
    else if (unit < 0x800) bytes += 2;
    else if (unit >= 0xd800 && unit <= 0xdbff && index + 1 < text.length) {
      const next = text.charCodeAt(index + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        index++;
      } else bytes += 3;
    } else bytes += 3;
  }
  return bytes;
}

const PRINTABLE = /^[\p{L}\p{M}\p{N}\p{P}\p{S} ]$/u;
const GRAPHEME_EXTEND = /^\p{Grapheme_Extend}$/u;

/**
 * Quotes text the way Rust's {:?} formats a str: \0 \t \r \n \\ \" escaped, characters that are
 * not printable or that extend a grapheme as \u{hex}, the rest as it is.
 */
export function rustDebug(text: string): string {
  let out = '"';
  for (const character of text) {
    switch (character) {
      case "\0":
        out += "\\0";
        break;
      case "\t":
        out += "\\t";
        break;
      case "\r":
        out += "\\r";
        break;
      case "\n":
        out += "\\n";
        break;
      case "\\":
        out += "\\\\";
        break;
      case '"':
        out += '\\"';
        break;
      default:
        if (!PRINTABLE.test(character) || GRAPHEME_EXTEND.test(character)) {
          out += `\\u{${character.codePointAt(0)!.toString(16)}}`;
        } else {
          out += character;
        }
    }
  }
  return out + '"';
}

interface Decimal {
  sign: number; // -1, 0 or 1
  digits: string; // no leading or trailing zeros; "" for zero
  exponent: number; // value = digits * 10^exponent
}

function decimal(text: string): Decimal {
  const match = /^(-?)([0-9]+)(?:\.([0-9]+))?(?:[eE]([+-]?[0-9]+))?$/.exec(text);
  if (match === null) throw new TypeError(`${text} is not a JSON number`);
  const fraction = match[3] ?? "";
  let digits = (match[2]! + fraction).replace(/^0+/, "");
  let exponent = Number(match[4] ?? "0") - fraction.length;
  if (digits === "") return { sign: 0, digits: "", exponent: 0 };
  const trailing = /0+$/.exec(digits);
  if (trailing !== null) {
    digits = digits.slice(0, trailing.index);
    exponent += trailing[0].length;
  }
  return { sign: match[1] === "-" ? -1 : 1, digits, exponent };
}

function numberText(value: unknown): string | undefined {
  if (value instanceof JsonNumber) return value.text;
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  if (typeof value === "bigint") return value.toString();
  return undefined;
}

/** Compares two numbers (JsonNumbers, doubles or bigints) by their exact decimal value. */
export function compareNumbers(a: unknown, b: unknown): number {
  const x = decimal(numberText(a)!);
  const y = decimal(numberText(b)!);
  if (x.sign !== y.sign) return x.sign < y.sign ? -1 : 1;
  if (x.sign === 0) return 0;
  // Compare magnitudes: first by the position of the leading digit, then digit by digit.
  const xTop = x.digits.length + x.exponent;
  const yTop = y.digits.length + y.exponent;
  let magnitude: number;
  if (xTop !== yTop) {
    magnitude = xTop < yTop ? -1 : 1;
  } else {
    const length = Math.max(x.digits.length, y.digits.length);
    const xs = x.digits.padEnd(length, "0");
    const ys = y.digits.padEnd(length, "0");
    magnitude = xs === ys ? 0 : xs < ys ? -1 : 1;
  }
  return x.sign * magnitude;
}

/** Whether a number (JsonNumber, double or bigint) is an integer. */
export function isIntegral(value: unknown): boolean {
  const text = numberText(value);
  if (text === undefined) return false;
  return decimal(text).exponent >= 0;
}

function isNumber(value: unknown): boolean {
  return numberText(value) !== undefined;
}

/**
 * Whether two values are the same JSON value: numbers by exact value (1 equals 1.0), objects
 * member by member, arrays item by item. Trees and ordinary values may be mixed.
 */
export function jsonEqual(a: unknown, b: unknown): boolean {
  if (a === null || a === undefined) return b === null || b === undefined;
  if (typeof a === "boolean" || typeof a === "string") return a === b;
  if (isNumber(a)) return isNumber(b) && compareNumbers(a, b) === 0;
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    return a.every((item, index) => jsonEqual(item, b[index]));
  }
  if (typeof a === "object") {
    if (typeof b !== "object" || b === null || Array.isArray(b) || isNumber(b)) return false;
    const x = a as Record<string, unknown>;
    const y = b as Record<string, unknown>;
    const keys = Object.keys(x).filter((key) => x[key] !== undefined);
    const other = Object.keys(y).filter((key) => y[key] !== undefined);
    if (keys.length !== other.length) return false;
    return keys.every((key) => Object.hasOwn(y, key) && jsonEqual(x[key], y[key]));
  }
  return false;
}
