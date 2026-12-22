// The schemas embedded in the package: copies of the protocol's, and the validator that applies them
// against the protocol's valid and invalid fixtures.

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { basename, join } from "node:path";
import { describe, test } from "node:test";

import { MalformedError, blank, parseMessage, parseTree } from "../src/json.ts";
import { SchemaError, def, validator } from "../src/internal/schema.ts";
import { SCHEMAS } from "../src/internal/schemas.ts";
import { generate } from "../scripts/sync-schemas.ts";
import { haveProtocol, protocolDir } from "./paths.ts";

const skip = haveProtocol ? false : "the protocol directory is not next to this package";

describe("schemas", () => {
  test("the embedded schemas are copies of the protocol's", { skip }, () => {
    const generated = generate(protocolDir);
    assert.equal(
      readFileSync(new URL("../src/internal/schemas.ts", import.meta.url), "utf8"),
      generated,
      "src/internal/schemas.ts differs from protocol/schema; run `npm run sync-schemas`",
    );
    for (const name of readdirSync(join(protocolDir, "schema"))) {
      assert.equal(SCHEMAS[name], readFileSync(join(protocolDir, "schema", name), "utf8"), name);
    }
    assert.equal(Object.keys(SCHEMAS).length, readdirSync(join(protocolDir, "schema")).length);
  });

  // Every fixture of the protocol: valid ones validate, invalid ones are rejected, malformed lines
  // are not accepted as messages, and the recorded exchanges validate line by line. This is the
  // conformance of section 14 for the binding's message checks.
  test("the protocol's fixtures", { skip }, () => {
    const manifest = JSON.parse(readFileSync(join(protocolDir, "fixtures", "MANIFEST.json"), "utf8"));
    const checker = validator();
    let valid = 0;
    let invalid = 0;
    for (const [path, entry] of Object.entries<{ schema: string; definition: string; expected: string; reason?: string }>(manifest.fixtures)) {
      const content = readFileSync(join(protocolDir, path));
      const definition = def(basename(entry.schema), entry.definition);
      let error: Error | undefined;
      try {
        const parsed = parseTree(content);
        error = checker.validate(definition, parsed.value);
      } catch (thrown) {
        error = thrown as Error;
      }
      if (entry.expected === "valid") {
        valid++;
        assert.equal(error, undefined, `${path} should validate against ${definition}: ${error?.message}`);
      } else {
        invalid++;
        assert.ok(error !== undefined, `${path} should be rejected by ${definition} (${entry.reason})`);
      }
    }
    assert.ok(valid > 0 && invalid > 0);
    for (const [path, entry] of Object.entries<{ reason: string }>(manifest.malformed)) {
      const content = readFileSync(join(protocolDir, path));
      let start = 0;
      const end = content.at(-1) === 0x0a ? content.length - 1 : content.length;
      for (let index = 0; index <= end; index++) {
        if (index === end || content[index] === 0x0a) {
          const line = content.subarray(start, index);
          start = index + 1;
          if (blank(line)) continue;
          assert.throws(() => parseMessage(line), MalformedError, `${path} was accepted as a message (${entry.reason})`);
        }
      }
    }
    for (const [path, entry] of Object.entries<{ schema: string; request: string; reply: string; pairs: number }>(manifest.exchanges)) {
      const lines = readFileSync(join(protocolDir, path), "utf8").replace(/\n$/, "").split("\n");
      assert.equal(lines.length, 2 * entry.pairs, path);
      const file = basename(entry.schema);
      lines.forEach((line, index) => {
        const definition = def(file, index % 2 === 0 ? entry.request : entry.reply);
        const error = checker.validate(definition, parseMessage(line).message);
        assert.equal(error, undefined, `${path} line ${index + 1}: ${error?.message}`);
      });
    }
  });

  test("issues point at the member", () => {
    const { message } = parseMessage(`{"v":1,"id":"h1","op":"start","params":{"task":{"input":{}},"config":{"version":1,"controller":{"kind":"builtin","name":"x","worker":"w"}}}}`);
    const error = validator().validate(def("host.schema.json", "StartRequest"), message);
    assert.ok(error instanceof SchemaError);
    assert.ok(error.path.startsWith("/params/config/controller"), error.message);
    assert.ok(validator().validate("nope.schema.json#/$defs/X", message) instanceof SchemaError);
    // Ordinary values validate as well as trees.
    assert.equal(validator().validate(def("common.schema.json", "Error"), { code: "x_mine", message: "m", retryable: false }), undefined);
    assert.ok(validator().validate(def("common.schema.json", "Error"), { code: "mine", message: "m" }) instanceof SchemaError);
  });
});
