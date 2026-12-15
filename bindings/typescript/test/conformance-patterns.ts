// Templates and patterns of the compatibility suite's scenario format (conformance/README.md,
// "Templates" and "Patterns"). Values are what JSON.parse returns; numbers compare by value.

export type Json = null | boolean | number | string | Json[] | { [member: string]: Json };
export type JsonMap = { [member: string]: Json };

const TEMPLATES = new Set(["$var", "$repeat", "$from"]);
const MATCHERS = new Set(["$any", "$absent", "$type", "$contains", "$exact", "$len", "$prefix"]);

/** A failure of a scenario, with a message that says where. */
export class ScenarioError extends Error {}

/** Marks a template expansion that may not use $from. */
export const NO_SOURCE = Symbol("no source");

export function isObject(value: unknown): value is JsonMap {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Compact JSON of a value, cut at 300 characters. */
export function short(value: unknown): string {
  let text: string;
  try {
    text = JSON.stringify(value, (_key, item: unknown) => (typeof item === "bigint" ? Number(item) : item)) ?? String(value);
  } catch {
    text = String(value);
  }
  const points = [...text];
  if (points.length > 300) return `${points.slice(0, 300).join("")}... (${Buffer.byteLength(text)} bytes)`;
  return text;
}

/** The member of a one-member object whose name starts with "$". */
export function keyword(value: unknown): [string, Json] | undefined {
  if (!isObject(value)) return undefined;
  const keys = Object.keys(value);
  if (keys.length !== 1 || !keys[0]!.startsWith("$")) return undefined;
  return [keys[0]!, value[keys[0]!]!];
}

export function isInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value);
}

export function asInt(value: unknown, what = "value"): number {
  if (!isInteger(value)) throw new ScenarioError(`the ${what} ${short(value)} is not an integer`);
  return value;
}

/** Replaces {"$var": name}, {"$repeat": [text, n]} and, with a source, {"$from": pointer}. */
export function expand(value: Json | undefined, saved: Map<string, Json>, source: Json | typeof NO_SOURCE = NO_SOURCE): Json {
  if (value === undefined) return null;
  const found = keyword(value);
  if (found !== undefined && TEMPLATES.has(found[0])) return template(found[0], found[1], saved, source);
  if (Array.isArray(value)) return value.map((item) => expand(item, saved, source));
  if (isObject(value)) {
    const out: JsonMap = {};
    for (const [key, item] of Object.entries(value)) out[key] = expand(item, saved, source);
    return out;
  }
  return value;
}

function template(name: string, argument: Json, saved: Map<string, Json>, source: Json | typeof NO_SOURCE): Json {
  if (name === "$var") {
    if (typeof argument !== "string" || !saved.has(argument)) throw new ScenarioError(`no step saved the variable ${short(argument)}`);
    return saved.get(argument)!;
  }
  if (name === "$repeat") {
    if (Array.isArray(argument) && argument.length === 2 && typeof argument[0] === "string" && isInteger(argument[1]) && argument[1] >= 0) {
      return argument[0].repeat(argument[1]);
    }
    throw new ScenarioError(`$repeat takes [text, count], not ${short(argument)}`);
  }
  if (source === NO_SOURCE) throw new ScenarioError("$from is only allowed in host replies and in the fake runtime's messages");
  const [found, value] = pointer(source, typeof argument === "string" ? argument : "\0");
  if (!found) throw new ScenarioError(`$from ${short(argument)}: the request has no such member`);
  return value;
}

/** Resolves a JSON Pointer (RFC 6901). */
export function pointer(document: Json, path: string): [boolean, Json] {
  if (path === "") return [true, document];
  if (!path.startsWith("/")) return [false, null];
  let current: Json = document;
  for (const raw of path.slice(1).split("/")) {
    const token = raw.replaceAll("~1", "/").replaceAll("~0", "~");
    if (isObject(current)) {
      if (!Object.hasOwn(current, token)) return [false, null];
      current = current[token]!;
    } else if (Array.isArray(current)) {
      if (!/^(0|[1-9][0-9]*)$/.test(token)) return [false, null];
      const index = Number(token);
      if (index >= current.length) return [false, null];
      current = current[index]!;
    } else {
      return [false, null];
    }
  }
  return [true, current];
}

/** JSON equality, numbers by value. */
export function equal(left: Json, right: Json): boolean {
  if (typeof left === "number" || typeof right === "number") return left === right;
  if (Array.isArray(left)) {
    return Array.isArray(right) && left.length === right.length && left.every((item, index) => equal(item, right[index]!));
  }
  if (isObject(left)) {
    if (!isObject(right)) return false;
    const keys = Object.keys(left);
    return keys.length === Object.keys(right).length && keys.every((key) => Object.hasOwn(right, key) && equal(left[key]!, right[key]!));
  }
  return left === right;
}

export function typeName(value: unknown): string {
  if (value === null) return "null";
  if (typeof value === "boolean") return "boolean";
  if (typeof value === "number") return "number";
  if (typeof value === "string") return "string";
  if (Array.isArray(value)) return "array";
  if (isObject(value)) return "object";
  return typeof value;
}

const escape = (key: string) => key.replaceAll("~", "~0").replaceAll("/", "~1");

/**
 * Matches actual (present false: the member is absent) against pattern. Returns undefined, or
 * where the first mismatch is.
 */
export function check(pattern: Json, actual: Json | undefined, present = true, path = "", strict = false): string | undefined {
  const at = path === "" ? "/" : path;
  const found = keyword(pattern);
  if (found !== undefined) {
    const [name, argument] = found;
    if (MATCHERS.has(name)) return matcher(name, argument, actual, present, at, strict);
    if (TEMPLATES.has(name)) return `${at}: the template ${name} was not expanded`;
    return `${at}: unknown matcher ${name}`;
  }
  if (!present || actual === undefined) return `${at}: missing, expected ${short(pattern)}`;
  if (isObject(pattern)) {
    if (!isObject(actual)) return `${at}: expected ${short(pattern)}, got ${short(actual)}`;
    for (const key of Object.keys(pattern).sort()) {
      const has = Object.hasOwn(actual, key);
      const problem = check(pattern[key]!, has ? actual[key] : undefined, has, `${path}/${escape(key)}`, strict);
      if (problem !== undefined) return problem;
    }
    if (strict) {
      const extra = Object.keys(actual).filter((key) => !Object.hasOwn(pattern, key)).sort();
      if (extra.length > 0) return `${at}: unexpected members ${extra.join(", ")} in ${short(actual)}`;
    }
    return undefined;
  }
  if (Array.isArray(pattern)) {
    if (!Array.isArray(actual)) return `${at}: expected ${short(pattern)}, got ${short(actual)}`;
    if (actual.length !== pattern.length) return `${at}: expected ${pattern.length} items, got ${actual.length}: ${short(actual)}`;
    for (let index = 0; index < pattern.length; index++) {
      const problem = check(pattern[index]!, actual[index], true, `${path}/${index}`, strict);
      if (problem !== undefined) return problem;
    }
    return undefined;
  }
  return equal(pattern, actual) ? undefined : `${at}: expected ${short(pattern)}, got ${short(actual)}`;
}

function matcher(name: string, argument: Json, actual: Json | undefined, present: boolean, at: string, strict: boolean): string | undefined {
  if (name === "$absent") return present ? `${at}: expected no member, got ${short(actual)}` : undefined;
  if (!present || actual === undefined) return `${at}: missing, expected ${name} ${short(argument)}`;
  switch (name) {
    case "$any":
      return undefined;
    case "$type":
      if (argument === "integer") return isInteger(actual) ? undefined : `${at}: expected a integer, got ${short(actual)}`;
      return typeName(actual) === argument ? undefined : `${at}: expected a ${String(argument)}, got ${short(actual)}`;
    case "$contains":
      if (!Array.isArray(actual)) return `${at}: expected an array, got ${short(actual)}`;
      for (const item of actual) if (check(argument, item, true, at, strict) === undefined) return undefined;
      return `${at}: no item matches ${short(argument)}: ${short(actual)}`;
    case "$exact":
      return check(argument, actual, true, at, true);
    case "$len": {
      let length: number;
      if (typeof actual === "string") length = [...actual].length;
      else if (Array.isArray(actual)) length = actual.length;
      else if (isObject(actual)) length = Object.keys(actual).length;
      else return `${at}: $len of a ${typeName(actual)}`;
      return argument === length ? undefined : `${at}: expected length ${short(argument)}, got ${length}`;
    }
    default: // $prefix
      if (typeof actual !== "string" || typeof argument !== "string" || !actual.startsWith(argument)) {
        return `${at}: expected a string starting with ${short(argument)}, got ${short(actual)}`;
      }
      return undefined;
  }
}
