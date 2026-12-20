// Helpers of the verified-diff tests (vdiff-fixtures.test.ts and vdiff.test.ts).

import assert from "node:assert/strict";
import { lstatSync, readFileSync, readdirSync, readlinkSync } from "node:fs";
import { join } from "node:path";

import { ReinsError } from "../src/errors.ts";

/** A file or link as the tests compare it: kind and bytes as hex. */
export type TreeMap = Record<string, [string, string]>;

/** Every file and link under root (directories are implied by paths). */
export function readTree(root: string, prefix = ""): TreeMap {
  const tree: TreeMap = {};
  for (const name of readdirSync(join(root, prefix)).sort()) {
    const relative = prefix === "" ? name : `${prefix}/${name}`;
    const full = join(root, relative);
    const info = lstatSync(full);
    if (info.isSymbolicLink()) {
      tree[relative] = ["link", readlinkSync(full, { encoding: "buffer" }).toString("hex")];
    } else if (info.isDirectory()) {
      Object.assign(tree, readTree(root, relative));
    } else if (info.isFile()) {
      tree[relative] = [(info.mode & 0o100) !== 0 ? "exec" : "file", readFileSync(full).toString("hex")];
    } else {
      tree[relative] = ["other", info.mode.toString(8)];
    }
  }
  return tree;
}

/** Asserts that error is a ReinsError with the code and every member of data. */
export function checkError(error: unknown, code: string, data: Record<string, unknown>): ReinsError {
  assert.ok(error instanceof ReinsError, `got ${String(error)}, want ${code} with ${JSON.stringify(data)}`);
  assert.equal(error.code, code, `${error.message}: want ${code}`);
  assert.ok(error.message !== "");
  for (const [key, want] of Object.entries(data)) {
    assert.deepEqual(error.data?.[key], want, `${error.message}: data.${key} (data ${JSON.stringify(error.data)})`);
  }
  return error;
}

/** The error a promise rejects with, failing when it resolves. */
export async function rejection(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  assert.fail("resolved, want a rejection");
}

