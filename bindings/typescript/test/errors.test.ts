// ReinsError and the registry: the 28 codes of version 1 against the protocol's schema, codes of
// applications (x_...), and errors to and from the objects of the wire.

import assert from "node:assert/strict";
import { test } from "node:test";

import { CODES, ClosedError, Code, ReinsError, codeOf, isApplicationCode, isCode, isRegisteredCode } from "../src/errors.ts";
import { stringify } from "../src/json.ts";
import { def, validator } from "../src/internal/schema.ts";

test("the registry has the 28 codes of version 1, in order", () => {
  assert.equal(CODES.length, 28);
  assert.equal(CODES[0], "invalid_message");
  assert.equal(CODES[27], "internal");
  assert.equal(Code.AlreadyResolved, "already_resolved");
  // The registry is the enum of the common schema's Error.code.
  for (const code of CODES) {
    assert.equal(validator().validate(def("common.schema.json", "Error"), { code, message: "m" }), undefined, code);
  }
  assert.ok(isRegisteredCode("blocked") && !isRegisteredCode("x_blocked"));
  assert.ok(isApplicationCode("x_mine") && !isApplicationCode("x_") && !isApplicationCode("x_Mine"));
});

test("an error keeps code, message, retryable and data", () => {
  const error = ReinsError.fromObject({ code: "tool_failed", message: "it broke", retryable: false, data: { cause: { code: "x_disk", message: "full", data: { n: 1 } } } });
  assert.ok(error instanceof Error && error instanceof ReinsError);
  assert.equal(error.code, Code.ToolFailed);
  assert.equal(error.message, "it broke");
  assert.equal(error.retryable, false);
  assert.equal(error.isRetryable, false);
  assert.ok(error.registered && !error.application);
  assert.equal(stringify(error), `{"code":"tool_failed","message":"it broke","retryable":false,"data":{"cause":{"code":"x_disk","message":"full","data":{"n":1}}}}`);
  assert.equal(error.errorCause?.code, "x_disk");
  assert.equal(String(error), "tool_failed: it broke");
  assert.ok(isCode(error, "tool_failed") && codeOf(new Error("x")) === undefined);
  const plain = new ReinsError("x_mine", "mine");
  assert.equal(stringify(plain), `{"code":"x_mine","message":"mine"}`);
  assert.equal(stringify(plain.withData("k", 1n << 64n)), `{"code":"x_mine","message":"mine","data":{"k":18446744073709551616}}`);
  assert.equal(new ReinsError("internal", "m", { data: {} }).toJSON().data !== undefined, true);
  assert.ok(new ClosedError("closed") instanceof Error);
});
