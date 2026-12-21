// The verified-diff applier against the protocol's fixtures (specification section 5.6): every
// fixture of protocol/fixtures/vdiff that MANIFEST.json lists is materialized in a directory,
// parsed and applied, and the directory must hold exactly the expected tree, or the error must
// have the expected code and data members and the directory must be unchanged. The TypeScript
// port of bindings/go/vdiff_fixtures_test.go.

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { chmodSync, mkdirSync, readFileSync, readdirSync, symlinkSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { describe, test } from "node:test";

import { ReinsError } from "../src/errors.ts";
import { VerifiedDiff, VerifiedMode, parseVerifiedDiff } from "../src/vdiff.ts";
import { tempDir } from "./helpers.ts";
import { haveProtocol, protocolDir } from "./paths.ts";
import { type TreeMap, checkError, readTree, rejection } from "./vdiff-helpers.ts";

const skip = haveProtocol ? false : "the protocol directory is not next to the package";

interface ManifestEntry {
  expect: string;
  reason?: string;
  sha256: string;
}

interface FixtureEntry {
  kind: string;
  content?: string;
  content_base64?: string;
  target?: string;
}

interface Fixture {
  diff: string;
  before: Record<string, FixtureEntry>;
  expect: { after?: Record<string, FixtureEntry>; error?: { code: string; data: Record<string, unknown> } };
}

function manifestVdiff(): Record<string, ManifestEntry> {
  if (!haveProtocol) return {};
  const manifest = JSON.parse(readFileSync(join(protocolDir, "fixtures", "MANIFEST.json"), "utf8")) as { vdiff?: Record<string, ManifestEntry> };
  assert.ok(manifest.vdiff !== undefined && Object.keys(manifest.vdiff).length > 0, "MANIFEST.json has no member vdiff");
  return manifest.vdiff;
}

function nodeOf(entry: FixtureEntry): [string, Buffer] {
  if (entry.kind === "link") return ["link", Buffer.from(entry.target!, "utf8")];
  if (entry.content !== undefined) return [entry.kind, Buffer.from(entry.content, "utf8")];
  return [entry.kind, Buffer.from(entry.content_base64!, "base64")];
}

function treeOf(entries: Record<string, FixtureEntry>): TreeMap {
  const tree: TreeMap = {};
  for (const [path, entry] of Object.entries(entries)) {
    const [kind, content] = nodeOf(entry);
    tree[path] = [kind, content.toString("hex")];
  }
  return tree;
}

/**
 * Whether the fixture has a symbolic link or an executable file, in its trees or in its diff. The
 * applier refuses links on Windows, which has no executable mode either.
 */
function needsPosix(fixture: Fixture): boolean {
  const entries = [...Object.values(fixture.before), ...Object.values(fixture.expect.after ?? {})];
  return entries.some((entry) => entry.kind !== "file") || /"(?:base|result)_mode":"(?:100755|120000)"/.test(fixture.diff);
}

function writeTree(root: string, entries: Record<string, FixtureEntry>): void {
  for (const [path, entry] of Object.entries(entries)) {
    const full = join(root, ...path.split("/"));
    mkdirSync(dirname(full), { recursive: true });
    const [kind, content] = nodeOf(entry);
    if (kind === "link") {
      symlinkSync(content.toString("utf8"), full);
    } else {
      writeFileSync(full, content);
      chmodSync(full, kind === "exec" ? 0o755 : 0o644);
    }
  }
}

describe("verified-diff fixtures", { skip }, () => {
  const manifest = manifestVdiff();

  test("MANIFEST.json lists every fixture of protocol/fixtures/vdiff", () => {
    const listed = readdirSync(join(protocolDir, "fixtures", "vdiff"))
      .filter((name) => name.endsWith(".json"))
      .map((name) => `fixtures/vdiff/${name}`)
      .sort();
    assert.deepEqual(listed, Object.keys(manifest).sort());
    const expects = new Set(Object.values(manifest).map((entry) => entry.expect));
    assert.ok(expects.has("applies") && expects.size > 1, [...expects].join(", "));
  });

  for (const key of Object.keys(manifest).sort()) {
    const entry = manifest[key]!;
    test(basename(key, ".json"), async (t) => {
      const raw = readFileSync(join(protocolDir, ...key.split("/")));
      assert.equal(createHash("sha256").update(raw).digest("hex"), entry.sha256, `the digest of ${key} is not the one MANIFEST.json lists`);
      const fixture = JSON.parse(raw.toString("utf8")) as Fixture;
      if (process.platform === "win32" && needsPosix(fixture)) {
        t.skip("a symbolic link or an executable file, which Windows does not have");
        return;
      }
      const before = treeOf(fixture.before);
      const root = join(tempDir(t, "reins-ts-vdiff-"), "root");
      mkdirSync(root);
      writeTree(root, fixture.before);
      assert.deepEqual(readTree(root), before, "the before tree was not materialized exactly");
      const expected = fixture.expect.error;
      let error: unknown;
      let diff: VerifiedDiff | undefined;
      try {
        diff = VerifiedDiff.parse(fixture.diff);
        let checked: unknown;
        try {
          await diff.check(root);
        } catch (failure) {
          checked = failure;
        }
        assert.equal(checked === undefined, expected === undefined, `check gives ${String(checked)}, the fixture expects ${JSON.stringify(expected)}`);
        await diff.applyTo(root);
      } catch (failure) {
        if (!(failure instanceof ReinsError)) throw failure;
        error = failure;
      }
      const got = readTree(root);
      if (expected !== undefined) {
        assert.equal(entry.expect, expected.code, `MANIFEST.json says ${JSON.stringify(entry)}`);
        const refused = checkError(error, expected.code, expected.data);
        if (entry.reason !== undefined) assert.equal(refused.data?.["reason"], entry.reason);
        assert.deepEqual(got, before, "a refused diff changed the directory");
        return;
      }
      assert.equal(error, undefined, `${String(error)}\n${fixture.diff}`);
      assert.deepEqual(got, treeOf(fixture.expect.after!));
      // Applied once, the diff no longer applies: every path differs from its base.
      if (diff!.files.length > 0) {
        checkError(await rejection(diff!.applyTo(root)), "stale_revision", {
          paths: diff!.files.map((file) => file.path),
          expected: diff!.baseRevision,
        });
        assert.deepEqual(readTree(root), got, "a second application changed the directory");
      }
    });
  }

  test("the parsed fields of a diff are its reins-file lines", async (t) => {
    const fixture = JSON.parse(readFileSync(join(protocolDir, "fixtures", "vdiff", "file-to-link.json"), "utf8")) as Fixture;
    const diff = parseVerifiedDiff(Buffer.from(fixture.diff, "utf8"));
    assert.ok(diff.baseRevision.startsWith("rev_") && diff.revision.startsWith("rev_"));
    assert.equal(diff.files.length, 1);
    const file = diff.files[0]!;
    assert.equal(file.path, "config");
    assert.equal(file.baseMode, VerifiedMode.File);
    assert.equal(file.resultMode, VerifiedMode.Link);
    assert.ok(file.base !== null);
    assert.equal(file.result, "sha256:" + createHash("sha256").update("a.txt").digest("hex"));
    const empty = VerifiedDiff.parse(new Uint8Array(0));
    assert.deepEqual(empty.files, []);
    assert.equal(empty.baseRevision, "");
    await empty.applyTo(tempDir(t, "reins-ts-vdiff-"));
    await empty.check(tempDir(t, "reins-ts-vdiff-"));
  });
});
