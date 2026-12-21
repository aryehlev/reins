// The verified-diff applier beyond the fixtures: refusals the fixtures do not spell out, links
// around the root, the size bound, a named pipe, an application interrupted at each of its writes
// (crash coverage of step 9), the Windows rules, and verifiedDiff of a run's result against a
// fake runtime and the real one. The TypeScript port of bindings/go/vdiff_test.go,
// vdiff_internal_test.go and vdiff_unix_test.go.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { cpSync, lstatSync, mkdirSync, readFileSync, readdirSync, readlinkSync, renameSync, symlinkSync, truncateSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";

import { hosted, staticPolicy } from "../src/config.ts";
import { disposable } from "../src/types.ts";
import type { DiffRef } from "../src/types.ts";
import { script } from "../src/script.ts";
import { Run } from "../src/agent.ts";
import { MAX_VERIFIED_FILE, VerifiedDiff, VerifiedMode, internals } from "../src/vdiff.ts";
import { attachFake, connect, noRuntime, op, step, tempDir } from "./helpers.ts";
import { checkError, readTree, rejection } from "./vdiff-helpers.ts";

const posixOnly = process.platform === "win32" ? "symbolic links" : false;

function digest(content: string | Uint8Array): string {
  return "sha256:" + createHash("sha256").update(content).digest("hex");
}

function hex(text: string): string {
  return Buffer.from(text, "utf8").toString("hex");
}

type Line = [path: string, base: string | null, result: string | null, baseMode?: string, resultMode?: string];

/** A verified diff from rev_a to rev_b with the lines (contents, null where absent) and body. */
function build(lines: Line[], body: string): string {
  let out = `reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}\n`;
  for (const [path, base, result, baseMode, resultMode] of lines) {
    const member: Record<string, unknown> = { path, base: null, base_mode: null, result: null, result_mode: null };
    if (base !== null) Object.assign(member, { base: digest(base), base_mode: baseMode ?? VerifiedMode.File });
    if (result !== null) Object.assign(member, { result: digest(result), result_mode: resultMode ?? VerifiedMode.File });
    out += `reins-file: ${JSON.stringify(member)}\n`;
  }
  return `${out}\n${body}`;
}

function createText(path: string, line: string): string {
  return `diff --git a/${path} b/${path}\nnew file mode 100644\n--- /dev/null\n+++ b/${path}\n@@ -0,0 +1,1 @@\n+${line}\n`;
}

function parseRefusal(text: string | Uint8Array): unknown {
  try {
    VerifiedDiff.parse(text);
  } catch (error) {
    return error;
  }
  assert.fail("parsed, want a refusal");
}

const VALID = build([["a.txt", null, "x\n"]], createText("a.txt", "x"));
const ZEROS = "0".repeat(40);
const binary = (literal: string) =>
  build([["big.bin", null, "x"]], `diff --git a/big.bin b/big.bin\nnew file mode 100644\nindex ${ZEROS}..${ZEROS}\nGIT binary patch\n${literal}`);
const header = (object: string) => `reins-diff: ${object}\n${VALID.slice(VALID.indexOf("\n") + 1)}`;
const surrogatePath = (path: string, body: string) =>
  `reins-diff: {"base_revision":"rev_a","revision":"rev_b","version":1}\n` +
  `reins-file: {"base":null,"base_mode":null,"path":"${path}","result":"${digest("x\n")}","result_mode":"100644"}\n\n${body}`;

const MALFORMED: Record<string, string | Uint8Array> = {
  "a literal over 1 GiB": binary("literal 1073741825\nAzzzzz\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
  "a length character out of range": binary("literal 1\n0cmV+b\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
  "a base85 line of the wrong length": binary("literal 1\nAcmV+b0R\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
  "a base85 group above four bytes": binary("literal 1\nA|||||\n\nliteral 0\nKcmV+b0RR6000031\n\n"),
  "a hunk count of 5000 digits": VALID.replace("+1,1 @@", `+1,${"9".repeat(5000)} @@`),
  "an unpaired surrogate escape": surrogatePath("\\ud800.txt", createText("\ufffd.txt", "x")),
  "an unpaired surrogate escape in a path step 2 refuses": surrogatePath("\\ud800/../x", createText("x", "x")),
  "a version written as 1.0": header(`{"base_revision":"rev_a","revision":"rev_b","version":1.0}`),
  "a version that is true": header(`{"base_revision":"rev_a","revision":"rev_b","version":true}`),
  "a repeated member": header(`{"base_revision":"rev_a","revision":"rev_b","version":1,"version":1}`),
  "a mode that is a list": VALID.replace(`"result_mode":"100644"`, `"result_mode":["100644"]`),
  "not UTF-8": Buffer.concat([Buffer.from(`reins-diff: {"base_revision":"rev_`), Buffer.of(0xff), Buffer.from(VALID.slice(VALID.indexOf(`","revision"`)))]),
  "a string that is not Unicode text": VALID + "\udcff",
};

describe("verified diffs", () => {
  for (const [name, content] of Object.entries(MALFORMED)) {
    test(`refused as bad_format: ${name}`, () => {
      assert.notEqual(content, VALID);
      checkError(parseRefusal(content), "validation_failed", { stage: "input", reason: "bad_format" });
    });
  }

  test("valid inputs parse", () => {
    VerifiedDiff.parse(VALID);
    VerifiedDiff.parse(Buffer.from(VALID));
    const paired = surrogatePath("\\ud83d\\ude00.txt", createText("\u{1f600}.txt", "x"));
    assert.equal(VerifiedDiff.parse(paired).files[0]!.path, "\u{1f600}.txt");
  });

  test("format characters at the end of paths apply; White_Space does not", async (t) => {
    const root = tempDir(t, "reins-ts-vdiff-");
    const path = "abc\u202etxt.exe";
    await VerifiedDiff.parse(build([[path, null, "x\n"]], createText(path, "x"))).applyTo(root);
    assert.deepEqual(readTree(root), { [path]: ["file", hex("x\n")] });
    for (const bad of ["a\u00a0", "a\u0085", "a\u3000", "x/.Git/y", "c:x", "a\\b"]) {
      checkError(parseRefusal(build([[bad, null, "x\n"]], createText(bad, "x"))), "validation_failed", { reason: "bad_path", file: bad });
    }
    // U+FEFF, U+200B and U+180E are not White_Space; JavaScript's \s holds U+FEFF.
    for (const fine of ["a\ufeff", "a\u200b", "a\u180e"]) VerifiedDiff.parse(build([[fine, null, "x\n"]], createText(fine, "x")));
  });

  test("links around the root", { skip: posixOnly }, async (t) => {
    const dir = tempDir(t, "reins-ts-vdiff-");
    const real = join(dir, "real");
    mkdirSync(real);
    const linked = join(dir, "linked");
    symlinkSync(real, linked);
    await VerifiedDiff.parse(VALID).applyTo(linked);
    assert.deepEqual(readTree(real), { "a.txt": ["file", hex("x\n")] });
    symlinkSync("loop", join(real, "loop"));
    const through = VerifiedDiff.parse(build([["loop/x", null, "x\n"]], createText("loop/x", "x")));
    checkError(await rejection(through.applyTo(real)), "validation_failed", { reason: "bad_path", file: "loop/x" });
    const retarget = VerifiedDiff.parse(
      build(
        [["loop", "loop", "a.txt", VerifiedMode.Link, VerifiedMode.Link]],
        "diff --git a/loop b/loop\n--- a/loop\n+++ b/loop\n@@ -1,1 +1,1 @@\n-loop\n\\ No newline at end of file\n+a.txt\n\\ No newline at end of file\n",
      ),
    );
    await retarget.applyTo(real);
    assert.deepEqual(readTree(real), { "a.txt": ["file", hex("x\n")], loop: ["link", hex("a.txt")] });
    // A root that does not exist, or is a file, is an I/O error.
    const missing = await rejection(VerifiedDiff.parse(VALID).applyTo(join(dir, "missing")));
    assert.equal((missing as { code?: string }).code, "ENOENT");
    const file = await rejection(VerifiedDiff.parse(VALID).applyTo(join(real, "a.txt")));
    assert.equal((file as { code?: string }).code, "ENOTDIR");
  });

  test("a file over the bound is refused from its size", async (t) => {
    const root = tempDir(t, "reins-ts-vdiff-");
    const big = join(root, "big.txt");
    writeFileSync(big, "");
    try {
      truncateSync(big, MAX_VERIFIED_FILE + 1);
    } catch (error) {
      t.skip(`no sparse file here: ${String(error)}`);
      return;
    }
    const diff = VerifiedDiff.parse(
      build([["big.txt", "x\n", null]], "diff --git a/big.txt b/big.txt\ndeleted file mode 100644\n--- a/big.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n"),
    );
    checkError(await rejection(diff.applyTo(root)), "validation_failed", {
      reason: "too_large",
      file: "big.txt",
      limit: MAX_VERIFIED_FILE,
      size: MAX_VERIFIED_FILE + 1,
    });
  });

  test("a named pipe is not regular", { skip: process.platform === "win32" ? "named pipes" : false }, async (t) => {
    const root = tempDir(t, "reins-ts-vdiff-");
    execFileSync("mkfifo", [join(root, "a.txt")]);
    const diff = VerifiedDiff.parse(
      build([["a.txt", "x\n", null]], "diff --git a/a.txt b/a.txt\ndeleted file mode 100644\n--- a/a.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n"),
    );
    checkError(await rejection(diff.applyTo(root)), "validation_failed", { reason: "not_regular", file: "a.txt" });
    assert.ok(lstatSync(join(root, "a.txt")).isFIFO());
  });
});

const INTERRUPTED = build(
  [
    ["a.txt", "one\n", "ONE\n"],
    ["gone.txt", "bye\n", null],
    ["new/deeper/b.txt", null, "b\n"],
    ["to.link", null, "a.txt", undefined, VerifiedMode.Link],
  ],
  "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n" +
    "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\n--- a/gone.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n" +
    "diff --git a/new/deeper/b.txt b/new/deeper/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new/deeper/b.txt\n@@ -0,0 +1,1 @@\n+b\n" +
    "diff --git a/to.link b/to.link\nnew file mode 120000\n--- /dev/null\n+++ b/to.link\n@@ -0,0 +1,1 @@\n+a.txt\n\\ No newline at end of file\n",
);
const WRITES = ["temporary", "mkdir", "mkdir", "temporary", "temporary", "rename", "rename", "rename", "remove"];

/** Every entry under root: directories as "dir", files as their content, links as "-> target". */
function snapshot(root: string, prefix = ""): Record<string, string> {
  const entries: Record<string, string> = {};
  for (const name of readdirSync(join(root, prefix))) {
    const relative = prefix === "" ? name : `${prefix}/${name}`;
    const full = join(root, relative);
    const info = lstatSync(full);
    if (info.isSymbolicLink()) entries[relative] = `-> ${readlinkSync(full)}`;
    else if (info.isDirectory()) Object.assign(entries, { [relative]: "dir" }, snapshot(root, relative));
    else entries[relative] = readFileSync(full, "utf8");
  }
  return entries;
}

function fresh(root: string): string {
  mkdirSync(root);
  writeFileSync(join(root, "a.txt"), "one\n");
  writeFileSync(join(root, "gone.txt"), "bye\n");
  return root;
}

describe("an application interrupted at each of its writes", { skip: posixOnly }, () => {
  test("the writes in order", async (t) => {
    const writes: string[] = [];
    internals.writeHook = (kind) => void writes.push(kind);
    t.after(() => (internals.writeHook = undefined));
    const root = fresh(join(tempDir(t, "reins-ts-vdiff-"), "root"));
    await VerifiedDiff.parse(INTERRUPTED).applyTo(root);
    // 2 directories, 3 temporaries, 3 renames, 1 deletion.
    assert.deepEqual(writes, WRITES);
    assert.deepEqual(readTree(root), { "a.txt": ["file", hex("ONE\n")], "new/deeper/b.txt": ["file", hex("b\n")], "to.link": ["link", hex("a.txt")] });
  });

  // The crash coverage of the applier's writes: an application interrupted at each of its writes
  // leaves no temporary behind; when nothing was renamed yet the directory is exactly as it was
  // and the diff applies afterwards, otherwise check and a new application report stale_revision
  // naming exactly the paths already written, and write nothing.
  for (const [k, kind] of WRITES.entries()) {
    test(`${kind}-${k}`, async (t) => {
      const diff = VerifiedDiff.parse(INTERRUPTED);
      const root = fresh(join(tempDir(t, "reins-ts-vdiff-"), "root"));
      const original = snapshot(root);
      let calls = 0;
      const interrupted = new Error("interrupted");
      internals.writeHook = () => {
        calls++;
        if (calls === k + 1) throw interrupted;
      };
      t.after(() => (internals.writeHook = undefined));
      assert.equal(await rejection(diff.applyTo(root)), interrupted);
      internals.writeHook = undefined;
      assert.deepEqual(
        Object.keys(snapshot(root)).filter((path) => path.includes(".reins-vdiff-")),
        [],
        "a temporary is left",
      );
      const renames = WRITES.slice(0, k).filter((write) => write === "rename").length;
      const written = [...["a.txt", "new/deeper/b.txt", "to.link"].slice(0, renames), ...(k > 8 ? ["gone.txt"] : [])].sort();
      if (written.length === 0) {
        assert.deepEqual(snapshot(root), original, "nothing was renamed, yet the directory changed");
        await diff.applyTo(root);
        return;
      }
      const before = snapshot(root);
      checkError(await rejection(diff.check(root)), "stale_revision", { paths: written, expected: "rev_a" });
      checkError(await rejection(diff.applyTo(root)), "stale_revision", { paths: written, expected: "rev_a" });
      assert.deepEqual(snapshot(root), before, "a refused application changed the directory");
    });
  }
});

function createLink(path: string, target: string): string {
  return `diff --git a/${path} b/${path}\nnew file mode 120000\n--- /dev/null\n+++ b/${path}\n@@ -0,0 +1,1 @@\n+${target}\n\\ No newline at end of file\n`;
}

// A segment NTFS or HFS+ reads as .git (an 8.3 short name, an ignorable code point, a trailing
// dot or space, an alternate data stream) is refused like .git, on every platform, as a path
// (step 2) and inside a link's target (step 8), as reins-tools refuses it; names that only look
// alike apply. Revert check: with the ASCII-only .git comparison these parse and apply.
describe("aliases of .git", () => {
  for (const path of [
    "GIT~1/hooks/pre-commit",
    "sub/git~12/config",
    ".g\u200cit/hooks/pre-commit",
    ".\ufeffgit/config",
    "\u206a.GiT\u202e/config",
    ".git./hooks/x",
    ".git. ./x",
    ".git:stream/x",
    ".GIT::$INDEX_ALLOCATION/x",
  ]) {
    test(`the path ${JSON.stringify(path)} is refused`, () => {
      checkError(parseRefusal(build([[path, null, "evil\n"]], createText(path, "evil"))), "validation_failed", {
        stage: "input",
        reason: "bad_path",
        file: path,
      });
    });
  }
  for (const target of ["GIT~1/hooks", "x/../.g\u200dit/config", ".git./config", "sub/.Git:x/y", "git~3"]) {
    test(`the link target ${JSON.stringify(target)} is refused`, { skip: posixOnly }, async (t) => {
      const root = tempDir(t, "reins-ts-vdiff-");
      const diff = VerifiedDiff.parse(build([["l", null, target, undefined, VerifiedMode.Link]], createLink("l", target)));
      checkError(await rejection(diff.applyTo(root)), "validation_failed", { stage: "input", reason: "bad_path", file: "l" });
      assert.deepEqual(snapshot(root), {});
    });
  }
  for (const path of [".github/x", "git~a/x", "git~/x", "x.git/y", "git~1x/y", ".gitignore", "ab:.git/x", "git/x"]) {
    test(`${JSON.stringify(path)} only looks alike and applies`, async (t) => {
      const root = tempDir(t, "reins-ts-vdiff-");
      const diff = VerifiedDiff.parse(build([[path, null, "x\n"]], createText(path, "x")));
      if (process.platform === "win32" && path.includes(":")) {
        checkError(await rejection(diff.applyTo(root)), "validation_failed", { stage: "input", reason: "windows_name", file: path });
        return;
      }
      await diff.applyTo(root);
      assert.deepEqual(readTree(root), { [path]: ["file", hex("x\n")] });
    });
  }
});

// A link target with a NUL byte cannot be written: step 8 refuses it as bad_path with data.file,
// a ReinsError like every other refusal, and nothing is written. Revert check: without the NUL
// rule applyTo rejects with the TypeError (ERR_INVALID_ARG_VALUE) of fs.symlink.
test("a NUL in a link target is bad_path", async (t) => {
  const root = tempDir(t, "reins-ts-vdiff-");
  const target = "a\u0000b";
  const diff = VerifiedDiff.parse(build([["l", null, target, undefined, VerifiedMode.Link]], createLink("l", target)));
  const data = { stage: "input", reason: "bad_path", file: "l" };
  checkError(await rejection(diff.check(root)), "validation_failed", data);
  checkError(await rejection(diff.applyTo(root)), "validation_failed", data);
  assert.deepEqual(snapshot(root), {});
});

// A directory of the diff replaced by a symbolic link to a directory outside the root while the
// diff is written (by another process, here by the write hook just before each kind of write) is
// refused with bad_path at that write: nothing is created, renamed or deleted outside the root.
// Revert check: without checkChain the file lands (or is deleted) outside the root.
describe("each write checks the directories above its path again", { skip: posixOnly }, () => {
  const modify = build([["src/a.txt", "one\n", "ONE\n"]], "diff --git a/src/a.txt b/src/a.txt\n--- a/src/a.txt\n+++ b/src/a.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n");
  const create = build(
    [["src/new/b.txt", null, "b\n"]],
    "diff --git a/src/new/b.txt b/src/new/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/src/new/b.txt\n@@ -0,0 +1,1 @@\n+b\n",
  );
  const remove = build(
    [["src/gone.txt", "bye\n", null]],
    "diff --git a/src/gone.txt b/src/gone.txt\ndeleted file mode 100644\n--- a/src/gone.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n",
  );
  const cases: [kind: string, name: string, text: string, file: string][] = [
    ["mkdir", "create", create, "src/new/b.txt"],
    ["temporary", "modify", modify, "src/a.txt"],
    ["temporary", "create", create, "src/new/b.txt"],
    ["rename", "modify", modify, "src/a.txt"],
    ["rename", "create", create, "src/new/b.txt"],
    ["remove", "delete", remove, "src/gone.txt"],
  ];
  for (const [kind, name, text, file] of cases) {
    test(`${kind}-${name}`, async (t) => {
      const base = tempDir(t, "reins-ts-vdiff-");
      const root = join(base, "root");
      const outside = join(base, "outside");
      mkdirSync(join(root, "src"), { recursive: true });
      mkdirSync(outside);
      writeFileSync(join(root, "src", "a.txt"), "one\n");
      writeFileSync(join(root, "src", "gone.txt"), "bye\n");
      const moved = join(outside, "moved");
      let swapped = false;
      internals.writeHook = (write) => {
        if (write === kind && !swapped) {
          swapped = true;
          renameSync(join(root, "src"), moved);
          symlinkSync(moved, join(root, "src"));
        }
      };
      t.after(() => (internals.writeHook = undefined));
      let error: unknown;
      try {
        await VerifiedDiff.parse(text).applyTo(root);
      } catch (caught) {
        error = caught;
      }
      internals.writeHook = undefined;
      assert.ok(swapped, `no ${kind} write`);
      // Outside the root: the directory as it was moved there, untouched.
      assert.deepEqual(snapshot(outside), { moved: "dir", "moved/a.txt": "one\n", "moved/gone.txt": "bye\n" }, String(error));
      checkError(error, "validation_failed", { stage: "input", reason: "bad_path", file });
    });
  }
});

test("the Windows rules, on every platform", async (t) => {
  const withLink = VerifiedDiff.parse(
    build(
      [
        ["a.txt", null, "a\n"],
        ["b.link", null, "a.txt", undefined, VerifiedMode.Link],
      ],
      "diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1,1 @@\n+a\n" +
        "diff --git a/b.link b/b.link\nnew file mode 120000\n--- /dev/null\n+++ b/b.link\n@@ -0,0 +1,1 @@\n+a.txt\n\\ No newline at end of file\n",
    ),
  );
  const create = (path: string) => VerifiedDiff.parse(build([[path, null, "x\n"]], createText(path, "x")));
  const previous = internals.windows;
  t.after(() => (internals.windows = previous));
  internals.windows = true;
  const root = join(tempDir(t, "reins-ts-vdiff-"), "root");
  mkdirSync(root);
  checkError(await rejection(withLink.applyTo(root)), "validation_failed", { reason: "links_unsupported", file: "b.link" });
  assert.deepEqual(snapshot(root), {});
  for (const path of ["aux.c", "dir/COM1", "LPT\u00b3.txt", "a/b:c", "q?.txt", "trailing.", "con .txt", "conin$", "x/<y"]) {
    checkError(await rejection(create(path).applyTo(root)), "validation_failed", { reason: "windows_name", file: path });
  }
  await create("aux1.c").applyTo(root);
  await create("COM10").applyTo(root);
  internals.windows = false;
  if (process.platform !== "win32") {
    for (const path of ["aux.c", "a/b:c"]) await create(path).applyTo(root);
    const other = join(tempDir(t, "reins-ts-vdiff-"), "other");
    mkdirSync(other);
    await withLink.applyTo(other);
    assert.deepEqual(readTree(other), { "a.txt": ["file", hex("a\n")], "b.link": ["link", hex("a.txt")] });
  }
});

test("Run.verifiedDiff reads a result's diff, checks it against its reference and parses it", async (t) => {
  const content = Buffer.from(VALID, "utf8");
  const good: DiffRef = { ref: "diff_1", workspace: "ws_1", base_revision: "rev_a", revision: "rev_b", bytes: content.length, digest: digest(content) };
  const cases: [string, DiffRef, string | undefined][] = [
    ["the diff of its reference", good, undefined],
    ["a digest that differs", { ...good, digest: digest("other") }, "digest_mismatch"],
    ["a size that differs", { ...good, bytes: content.length + 1, digest: undefined }, "digest_mismatch"],
    ["revisions that differ", { ref: "diff_1", workspace: "ws_1", base_revision: "rev_a", revision: "rev_c" }, "bad_format"],
  ];
  for (const [name, ref, reason] of cases) {
    await t.test(name, async (t) => {
      const { client, fake } = await attachFake(t);
      const reading = new Run("r1", client).verifiedDiff(ref, step());
      const request = await fake.await(op("artifact"));
      assert.equal((request["params"] as { ref: string }).ref, "diff_1");
      fake.send({
        v: 1,
        id: request["id"],
        result: {
          artifact: { ref: "diff_1", kind: "diff", bytes: content.length, digest: digest(content) },
          offset: 0,
          next: content.length,
          eof: true,
          encoding: "utf8",
          content: VALID,
        },
      });
      if (reason === undefined) {
        const diff = await reading;
        assert.deepEqual(
          diff.files.map((file) => file.path),
          ["a.txt"],
        );
        return;
      }
      checkError(await rejection(reading), "validation_failed", { reason, ref: "diff_1" });
    });
  }
});

test("Client.verifiedDiff applies a run's diff to a copy of its source", { skip: noRuntime }, async (t) => {
  const dir = tempDir(t, "reins-ts-vdiff-");
  const source = join(dir, "source");
  mkdirSync(source);
  writeFileSync(join(source, "notes.txt"), "one\ntwo\n");
  writeFileSync(join(source, "old.txt"), "old\n");
  writeFileSync(join(source, "keep.txt"), "keep\n");
  const edit = script(async (ctx) => {
    const notes = (await ctx.tool("workspace.read", { path: "notes.txt" })).value as unknown as { digest: string };
    await ctx.tool("workspace.write", { path: "notes.txt", content: "one\nTWO\n", base_hash: notes.digest });
    await ctx.tool("workspace.write", { path: "sub/new.txt", content: "new\n", base_hash: null });
    const old = (await ctx.tool("workspace.read", { path: "old.txt" })).value as unknown as { digest: string };
    await ctx.tool("workspace.write", { path: "old.txt", content: null, base_hash: old.digest });
    return ctx.success({ done: true });
  });
  const { client } = await connect(t, { controllers: { edit } });
  const snapshot = await client.start(
    {
      task: { goal: "edit", workspace: disposable(source, "fs.read", "fs.write") },
      config: { controller: hosted("edit"), tools: ["workspace.read", "workspace.write"], policy: staticPolicy("allow"), grants: ["fs.read", "fs.write"] },
    },
    step(),
  );
  const result = await client.wait(snapshot.run, { ...step(), timeoutMs: 60_000 });
  assert.equal(result.status, "completed", JSON.stringify(result));
  assert.equal(result.diffs.length, 1);
  const diff = await client.verifiedDiff(snapshot.run, result.diffs[0]!, step());
  assert.deepEqual(
    diff.files.map((file) => file.path),
    ["notes.txt", "old.txt", "sub/new.txt"],
  );
  assert.equal(diff.baseRevision, result.diffs[0]!.base_revision);
  const copy = join(dir, "copy");
  cpSync(source, copy, { recursive: true });
  await diff.check(copy);
  await diff.applyTo(copy);
  assert.deepEqual(readTree(copy), { "keep.txt": ["file", hex("keep\n")], "notes.txt": ["file", hex("one\nTWO\n")], "sub/new.txt": ["file", hex("new\n")] });
  assert.deepEqual(readTree(source), { "keep.txt": ["file", hex("keep\n")], "notes.txt": ["file", hex("one\ntwo\n")], "old.txt": ["file", hex("old\n")] });
  checkError(await rejection(diff.applyTo(copy)), "stale_revision", { paths: ["notes.txt", "old.txt", "sub/new.txt"] });
});
