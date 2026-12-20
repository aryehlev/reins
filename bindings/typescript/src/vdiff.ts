// Verified diffs (protocol section 5.6): a diff artifact whose first line starts with
// "reins-diff: " states the digest and mode of every path it changes before and after, so that a
// host can apply it to a copy of the workspace's origin and know that it got exactly the content
// of the run, or nothing. VerifiedDiff.parse checks the text (steps 1 to 3), check also checks a
// directory without writing (steps 4 to 8) and applyTo writes it (step 9). A run's diff is read
// with Run.verifiedDiff or Client.verifiedDiff.

import { createHash, randomBytes } from "node:crypto";
import { constants } from "node:fs";
import * as fs from "node:fs/promises";
import * as nodePath from "node:path";

import { ReinsError } from "./errors.ts";
import { JsonNumber, MalformedError, parseTree, type Tree, type TreeObject } from "./json.ts";
import type { DiffRef } from "./types.ts";

/** The largest binary literal of a verified diff, in bytes (section 5.6, format rule 5). */
export const MAX_VERIFIED_LITERAL = 2 ** 30;

/**
 * The largest file check and applyTo read at a path the diff names: the bound of a binary
 * literal. A larger file is refused with validation_failed, data.reason "too_large", data.file,
 * data.limit and data.size.
 */
export const MAX_VERIFIED_FILE = MAX_VERIFIED_LITERAL;

/** The modes of a verified diff. */
export const VerifiedMode = {
  File: "100644",
  Executable: "100755",
  Link: "120000",
} as const;

/** The data.reason values of the refusals of a verified diff (section 4.3). */
export const VerifiedDiffReason = {
  BadFormat: "bad_format",
  BadPath: "bad_path",
  NotRegular: "not_regular",
  DigestMismatch: "digest_mismatch",
  /** On Windows, a diff that would create a symbolic link, refused before anything is written. */
  LinksUnsupported: "links_unsupported",
  /** On Windows, a path with a segment that cannot be a Windows file name. */
  WindowsName: "windows_name",
  /** A file at a path of the diff larger than MAX_VERIFIED_FILE. */
  TooLarge: "too_large",
} as const;

/**
 * One reins-file line: a path and its state before and after. base and result are digests
 * ("sha256:<hex>") or null where the path is absent (base null: created; result null: deleted);
 * the modes are "100644", "100755", "120000" or null where it is absent.
 */
export interface VerifiedFile {
  readonly path: string;
  readonly base: string | null;
  readonly result: string | null;
  readonly baseMode: string | null;
  readonly resultMode: string | null;
}

/**
 * Test seams, not part of the package's API: windows applies the Windows rules (no links, Windows
 * file names) on any platform; writeHook, when set, is called before each write of applyTo with
 * the kind of write ("mkdir", "temporary", "rename", "remove") and the path, and an exception it
 * throws stops applyTo there, as a failure of that write would.
 */
export const internals: {
  windows: boolean;
  writeHook: ((kind: string, path: string) => void) | undefined;
} = { windows: process.platform === "win32", writeHook: undefined };

const MODES: ReadonlySet<string> = new Set(Object.values(VerifiedMode));
const DIGEST = /^sha256:[0-9a-f]{64}$/;
const REVISION = /^[!-~]{1,200}$/;
const HUNK = /^@@ -(0|[1-9][0-9]*),(0|[1-9][0-9]*) \+(0|[1-9][0-9]*),(0|[1-9][0-9]*) @@$/;
const INDEX = /^index ([0-9a-f]{40})\.\.([0-9a-f]{40})(?: (100644|100755|120000))?$/;
const LITERAL = /^literal (0|[1-9][0-9]*)$/;
const NO_NEWLINE = "\\ No newline at end of file";
const BASE85 = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
const TEMP_PREFIX = ".reins-vdiff-";
const EMPTY_DIGEST = digestOf(new Uint8Array(0));
// Unicode's White_Space property: a path does not end with one of them. JavaScript's \s differs
// (it holds U+FEFF and not U+0085).
const WHITE_SPACE: ReadonlySet<string> = new Set(
  "\t\n\u000b\u000c\r \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000",
);
const NOT_PATH = /[\u0000-\u001f\u007f-\u009f\u2028\u2029\\]/;
const WINDOWS_FORBIDDEN = /[\u0000-\u001f<>:"\\|?*]/;
const ASCII = /^[\u0000-\u007f]*$/;
const fatalDecoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const encoder = new TextEncoder();

type State = { digest: string; mode: string };
type VNode = { mode: string; content: Uint8Array };
type Hunk = { oldStart: number; oldCount: number; lines: { tag: string; text: Uint8Array }[]; oldEnd: boolean; newEnd: boolean };
type Section = {
  op: "create" | "delete" | "modify";
  oldMode: string | null;
  newMode: string | null;
  hunks?: Hunk[];
  binary?: { forward: Uint8Array; reverse: Uint8Array };
};
type Entry = { path: string; base: State | null; result: State | null; sections: Section[] };

function digestOf(content: Uint8Array): string {
  return "sha256:" + createHash("sha256").update(content).digest("hex");
}

function refusal(reason: string, message: string, data: Record<string, unknown> = {}): ReinsError {
  return new ReinsError("validation_failed", "input validation failed: " + message, { data: { stage: "input", reason, ...data } });
}

function badFormat(why: string): ReinsError {
  return refusal(VerifiedDiffReason.BadFormat, "the verified diff is malformed: " + why);
}

function fileError(reason: string, path: string, why: string, data: Record<string, unknown> = {}): ReinsError {
  return refusal(reason, `the path ${JSON.stringify(path)} ${why}`, { file: path, ...data });
}

/** A decimal number of a header; one too long for a double's integers fails later as it would unbounded. */
function headerNumber(text: string): number {
  return text.length > 15 ? Number.MAX_SAFE_INTEGER : Number(text);
}

function sameState(a: State | null, b: State | null): boolean {
  return a === null || b === null ? a === b : a.digest === b.digest && a.mode === b.mode;
}

function stateOf(node: VNode | null): State | null {
  return node === null ? null : { digest: digestOf(node.content), mode: node.mode };
}

function utf8Compare(a: string, b: string): number {
  return Buffer.compare(Buffer.from(a, "utf8"), Buffer.from(b, "utf8"));
}

function bytesEqual(a: Uint8Array, b: Uint8Array): boolean {
  return Buffer.from(a.buffer, a.byteOffset, a.byteLength).equals(b);
}

/** The JSON object of a verification line, which has exactly the members. */
function jsonLine(text: string, members: readonly string[]): TreeObject {
  let parsed: { value: Tree; surrogate: string | undefined };
  try {
    parsed = parseTree(text);
  } catch (error) {
    if (error instanceof MalformedError) throw badFormat(`a verification line is not JSON: ${error.message}`);
    throw error;
  }
  const value = parsed.value;
  if (
    value === null ||
    typeof value !== "object" ||
    Array.isArray(value) ||
    value instanceof JsonNumber ||
    Object.keys(value).length !== members.length ||
    !members.every((member) => Object.hasOwn(value, member))
  ) {
    throw badFormat(`a verification line does not have exactly the members ${members.join(", ")}`);
  }
  if (parsed.surrogate !== undefined) {
    // A path that is not Unicode text is refused rather than changed.
    throw badFormat("a verification line holds an unpaired surrogate escape");
  }
  return value as TreeObject;
}

function side(entry: TreeObject, digestKey: string, modeKey: string): State | null {
  const digest = entry[digestKey];
  const mode = entry[modeKey];
  if (digest === null && mode === null) return null;
  if (typeof digest !== "string" || !DIGEST.test(digest) || typeof mode !== "string" || !MODES.has(mode)) {
    throw badFormat(`${digestKey} and ${modeKey} are not a digest and a mode, or both null`);
  }
  return { digest, mode };
}

// The code points HFS+ ignores in names (git's is_hfs_dotgit list).
const HFS_IGNORABLE = /[\u200c-\u200f\u202a-\u202e\u206a-\u206f\ufeff]/g;

/**
 * Whether a segment is .git, or a name NTFS or HFS+ reads as .git, as reins-tools' is_git_alias
 * and git's is_ntfs_dotgit and is_hfs_dotgit decide: .git in any ASCII letter case once the code
 * points HFS+ ignores (U+200C-U+200F, U+202A-U+202E, U+206A-U+206F, U+FEFF) are removed,
 * everything from the first ":" (an NTFS alternate data stream) is cut and trailing dots and
 * spaces (which Win32 drops) are trimmed; or the 8.3 short name "git~" followed by digits. Every
 * platform refuses them, because a checkout written on one may be read on another.
 */
function isGitAlias(segment: string): boolean {
  const trimmed = segment.replace(HFS_IGNORABLE, "").split(":", 1)[0]!.replace(/[. ]+$/, "");
  if (!ASCII.test(trimmed)) return false;
  const lowered = trimmed.toLowerCase();
  return lowered === ".git" || /^git~[0-9]+$/.test(lowered);
}

function isAsciiLetter(character: string): boolean {
  return (character >= "a" && character <= "z") || (character >= "A" && character <= "Z");
}

/** Why a reins-file path breaks the rules of section 5.6, step 2; undefined when it does not. */
function pathProblem(path: string): string | undefined {
  if (path === "") return "is empty";
  if (path.startsWith("/") || (path.length >= 2 && isAsciiLetter(path[0]!) && path[1] === ":")) return "is absolute";
  if (NOT_PATH.test(path)) return "contains a control character, a line or paragraph separator or a backslash";
  // Every White_Space character is in the Basic Multilingual Plane, so the last code unit decides.
  if (WHITE_SPACE.has(path[path.length - 1]!)) return "ends with white space";
  for (const segment of path.split("/")) {
    if (segment === "" || segment === "." || segment === "..") return "has an empty, `.` or `..` segment";
    if (isGitAlias(segment)) return "has a `.git` segment, or one that NTFS or HFS+ reads as `.git`";
  }
  return undefined;
}

/**
 * Why a path cannot be a Windows file name; undefined when it can. The rules are reins-tools'
 * windows_name_problem: a device name with any extension (CON, PRN, AUX, NUL, CONIN$, CONOUT$,
 * COM0-9 and LPT0-9 with the superscripts 1, 2 and 3), a character of <>:"|?* or a control
 * character, a trailing dot or space.
 */
function windowsNameProblem(path: string): string | undefined {
  for (const name of path.split("/")) {
    const why = `is not a valid file name on Windows: ${JSON.stringify(name)}`;
    if (WINDOWS_FORBIDDEN.test(name)) return `${why} contains a character Windows does not allow in file names`;
    if (name.endsWith(".") || name.endsWith(" ")) return `${why} ends with a dot or a space`;
    const upper = name.split(".", 1)[0]!.replace(/ +$/, "").toUpperCase();
    if (
      ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].includes(upper) ||
      (upper.length === 4 && ["COM", "LPT"].includes(upper.slice(0, 3)) && "0123456789\u00b9\u00b2\u00b3".includes(upper[3]!))
    ) {
      return `${why} is a reserved device name`;
    }
  }
  return undefined;
}

/** One line of git's base85: a length character, then groups of five. */
function base85Line(line: string): Uint8Array {
  if (line === "" || !isAsciiLetter(line[0]!)) throw badFormat("a base85 line does not start with a length character");
  const first = line.charCodeAt(0);
  const length = first <= 0x5a ? first - 0x41 + 1 : first - 0x61 + 27;
  const body = line.slice(1);
  if (body.length !== Math.floor((length + 3) / 4) * 5) throw badFormat("a base85 line has the wrong length");
  const out = new Uint8Array((body.length / 5) * 4);
  for (let at = 0; at < body.length; at += 5) {
    let value = 0;
    for (let k = at; k < at + 5; k++) {
      const digit = BASE85.indexOf(body[k]!);
      if (digit < 0) throw badFormat("a base85 line has a character outside the alphabet");
      value = value * 85 + digit;
    }
    if (value > 0xffffffff) throw badFormat("a base85 group is larger than four bytes");
    const to = (at / 5) * 4;
    out[to] = Math.floor(value / 0x1000000) & 0xff;
    out[to + 1] = (value >>> 16) & 0xff;
    out[to + 2] = (value >>> 8) & 0xff;
    out[to + 3] = value & 0xff;
  }
  return out.subarray(0, length);
}

function adler32(data: Uint8Array): number {
  let a = 1;
  let b = 0;
  for (let at = 0; at < data.length; ) {
    const end = Math.min(data.length, at + 3800);
    for (; at < end; at++) {
      a += data[at]!;
      b += a;
    }
    a %= 65521;
    b %= 65521;
  }
  return (b * 65536 + a) >>> 0;
}

/**
 * The content of a zlib stream made of stored blocks only (format rule 5). Every binding decodes
 * these streams itself, so that a compressed block is refused the same way everywhere.
 */
function inflateStored(stream: Uint8Array): Uint8Array {
  if (stream.length < 2) throw badFormat("a zlib stream is too short");
  const cmf = stream[0]!;
  const flg = stream[1]!;
  if ((cmf & 0x0f) !== 8 || (cmf * 256 + flg) % 31 !== 0 || (flg & 0x20) !== 0) throw badFormat("a binary literal is not a zlib stream");
  let position = 2;
  const parts: Uint8Array[] = [];
  for (;;) {
    if (position + 5 > stream.length) throw badFormat("a zlib stream ends early");
    const header = stream[position]!;
    if (((header >> 1) & 3) !== 0) throw badFormat("a binary literal has a compressed block; only stored blocks are allowed");
    const length = stream[position + 1]! | (stream[position + 2]! << 8);
    const complement = stream[position + 3]! | (stream[position + 4]! << 8);
    if (complement !== (length ^ 0xffff)) throw badFormat("a stored block's length and its complement disagree");
    const start = position + 5;
    if (start + length > stream.length) throw badFormat("a zlib stream ends early");
    parts.push(stream.subarray(start, start + length));
    position = start + length;
    if ((header & 1) !== 0) break;
  }
  if (position + 4 !== stream.length) throw badFormat("a zlib stream lacks its checksum or has bytes after it");
  const out = Buffer.concat(parts);
  const checksum = ((stream[position]! << 24) >>> 0) + (stream[position + 1]! << 16) + (stream[position + 2]! << 8) + stream[position + 3]!;
  if (checksum !== adler32(out)) throw badFormat("a zlib stream's Adler-32 checksum does not match");
  return new Uint8Array(out.buffer, out.byteOffset, out.byteLength);
}

/** The lines of a diff's body, read in order. */
class Reader {
  readonly lines: string[];
  at: number;

  constructor(lines: string[], at: number) {
    this.lines = lines;
    this.at = at;
  }

  peek(): string | undefined {
    return this.at < this.lines.length ? this.lines[this.at] : undefined;
  }

  take(expected?: string): string {
    const line = this.peek();
    if (line === undefined) throw badFormat("the diff ends early");
    if (expected !== undefined && line !== expected) throw badFormat(`expected ${JSON.stringify(expected)}, found ${JSON.stringify(line)}`);
    this.at++;
    return line;
  }

  literal(): Uint8Array {
    const match = LITERAL.exec(this.take());
    if (match === null) throw badFormat("expected a `literal <n>` line");
    const size = headerNumber(match[1]!);
    if (size > MAX_VERIFIED_LITERAL) throw badFormat("a binary literal is larger than 1 GiB");
    const parts: Uint8Array[] = [];
    for (let line = this.take(); line !== ""; line = this.take()) parts.push(base85Line(line));
    const content = inflateStored(Buffer.concat(parts));
    if (content.length !== size) throw badFormat("a binary literal does not hold the number of bytes its header states");
    return content;
  }

  hunks(): Hunk[] {
    const hunks: Hunk[] = [];
    for (let line = this.peek(); line !== undefined && line.startsWith("@@ "); line = this.peek()) {
      const match = HUNK.exec(this.take());
      if (match === null) throw badFormat(`a bad hunk header ${JSON.stringify(line)}`);
      const hunk: Hunk = { oldStart: headerNumber(match[1]!), oldCount: headerNumber(match[2]!), lines: [], oldEnd: false, newEnd: false };
      if (hunk.oldCount > 0 && hunk.oldStart === 0) throw badFormat("a hunk that removes or keeps lines starts at line 0");
      let oldLeft = hunk.oldCount;
      let newLeft = headerNumber(match[4]!);
      while (oldLeft > 0 || newLeft > 0 || this.peek() === NO_NEWLINE) {
        const text = this.take();
        if (text === NO_NEWLINE) {
          const last = hunk.lines[hunk.lines.length - 1];
          if (last === undefined) throw badFormat("a no-newline marker without a line before it");
          const oldSide = last.tag === " " || last.tag === "-";
          const newSide = last.tag === " " || last.tag === "+";
          if ((oldSide && hunk.oldEnd) || (newSide && hunk.newEnd)) throw badFormat("two no-newline markers for one side of a hunk");
          hunk.oldEnd ||= oldSide;
          hunk.newEnd ||= newSide;
          continue;
        }
        // An empty line belongs to both sides here, as in the reference applier.
        const tag = text.slice(0, 1);
        const oldSide = tag === "" || tag === " " || tag === "-";
        const newSide = tag === "" || tag === " " || tag === "+";
        if ((hunk.oldEnd && oldSide) || (hunk.newEnd && newSide)) throw badFormat("a line follows the no-newline marker of its side");
        if (tag === " " && oldLeft > 0 && newLeft > 0) {
          oldLeft--;
          newLeft--;
        } else if (tag === "-" && oldLeft > 0) {
          oldLeft--;
        } else if (tag === "+" && newLeft > 0) {
          newLeft--;
        } else {
          throw badFormat(`a hunk line ${JSON.stringify(text)} that does not fit its header`);
        }
        hunk.lines.push({ tag, text: encoder.encode(text.slice(1)) });
      }
      hunks.push(hunk);
    }
    if (hunks.length === 0) throw badFormat("a text patch without hunks");
    return hunks;
  }
}

/** The sections of one reins-file line (format rule 4). */
function readSections(reader: Reader, entry: Entry): void {
  const { base, result, path } = entry;
  let plan: Section[];
  let changed: boolean[];
  if (base === null) {
    plan = [{ op: "create", oldMode: null, newMode: result!.mode }];
    changed = [result!.digest !== EMPTY_DIGEST];
  } else if (result === null) {
    plan = [{ op: "delete", oldMode: base.mode, newMode: null }];
    changed = [base.digest !== EMPTY_DIGEST];
  } else if ((base.mode === VerifiedMode.Link) !== (result.mode === VerifiedMode.Link)) {
    plan = [
      { op: "delete", oldMode: base.mode, newMode: null },
      { op: "create", oldMode: null, newMode: result.mode },
    ];
    changed = [base.digest !== EMPTY_DIGEST, result.digest !== EMPTY_DIGEST];
  } else {
    plan = [{ op: "modify", oldMode: base.mode, newMode: result.mode }];
    changed = [base.digest !== result.digest];
  }
  plan.forEach((section, index) => {
    reader.take(`diff --git a/${path} b/${path}`);
    if (section.op === "create") {
      reader.take(`new file mode ${section.newMode}`);
    } else if (section.op === "delete") {
      reader.take(`deleted file mode ${section.oldMode}`);
    } else if (section.oldMode !== section.newMode) {
      reader.take(`old mode ${section.oldMode}`);
      reader.take(`new mode ${section.newMode}`);
    }
    const line = reader.peek();
    if (line !== undefined && line.startsWith("--- ")) {
      reader.take(section.op === "create" ? "--- /dev/null" : `--- a/${path}`);
      reader.take(section.op === "delete" ? "+++ /dev/null" : `+++ b/${path}`);
      section.hunks = reader.hunks();
    } else if (line !== undefined && line.startsWith("index ")) {
      const match = INDEX.exec(reader.take());
      const same = section.op === "modify" && section.oldMode === section.newMode ? section.oldMode : undefined;
      if (match === null || match[3] !== same) throw badFormat(`a bad index line for ${JSON.stringify(path)}`);
      reader.take("GIT binary patch");
      const forward = reader.literal();
      const reverse = reader.literal();
      section.binary = { forward, reverse };
    }
    const has = section.hunks !== undefined || section.binary !== undefined;
    if (has !== changed[index]) {
      throw badFormat(`the section of ${JSON.stringify(path)} ${changed[index] ? "lacks" : "has"} a content part`);
    }
  });
  entry.sections = plan;
}

/** Content split into lines at line feeds; a final line feed ends the last line. */
function splitLines(content: Uint8Array): { lines: Uint8Array[]; newline: boolean } {
  if (content.length === 0) return { lines: [], newline: true };
  const newline = content[content.length - 1] === 0x0a;
  const body = newline ? content.subarray(0, content.length - 1) : content;
  const lines: Uint8Array[] = [];
  let start = 0;
  for (;;) {
    const end = body.indexOf(0x0a, start);
    if (end < 0) break;
    lines.push(body.subarray(start, end));
    start = end + 1;
  }
  lines.push(body.subarray(start));
  return { lines, newline };
}

function joinLines(lines: Uint8Array[], newline: boolean): Uint8Array {
  if (lines.length === 0) return new Uint8Array(0);
  const parts: Uint8Array[] = [];
  lines.forEach((line, index) => {
    if (index > 0) parts.push(Uint8Array.of(0x0a));
    parts.push(line);
  });
  if (newline) parts.push(Uint8Array.of(0x0a));
  const out = Buffer.concat(parts);
  return new Uint8Array(out.buffer, out.byteOffset, out.byteLength);
}

/** Hunks at exactly their stated positions, no fuzz, no offset (section 5.6, step 6). */
function patchText(old: Uint8Array, hunks: Hunk[]): Uint8Array {
  const split = splitLines(old);
  const lines = split.lines;
  let newline = split.newline;
  const out: Uint8Array[] = [];
  let done = 0;
  for (const hunk of hunks) {
    const start = hunk.oldCount > 0 ? hunk.oldStart - 1 : hunk.oldStart;
    if (start < done || start + hunk.oldCount > lines.length) {
      throw badFormat("a hunk overlaps the one before it or lies beyond the end of the file");
    }
    let at = start;
    for (const line of hunk.lines) {
      if (line.tag === "+") continue;
      if (!bytesEqual(lines[at]!, line.text)) throw badFormat("a hunk's context or removed lines do not match at its stated position");
      at++;
    }
    const reachesEnd = start + hunk.oldCount === lines.length;
    if (hunk.oldEnd && !(reachesEnd && hunk.oldCount > 0)) {
      throw badFormat("a no-newline marker on a line that is not the last line of the old content");
    }
    if (reachesEnd && hunk.oldCount > 0 && hunk.oldEnd === newline) {
      throw badFormat("a hunk disagrees with the old content about its final line feed");
    }
    if (hunk.newEnd && !reachesEnd) throw badFormat("a no-newline marker on a line that is not the last line of the new content");
    out.push(...lines.slice(done, start));
    for (const line of hunk.lines) if (line.tag !== "-") out.push(line.text);
    done = start + hunk.oldCount;
    if (reachesEnd) newline = !hunk.newEnd;
  }
  out.push(...lines.slice(done));
  return joinLines(out, newline);
}

/** The new state of one path from its current state (section 5.6, step 6). */
function applySections(node: VNode | null, sections: Section[]): VNode | null {
  for (const section of sections) {
    const old = node === null ? new Uint8Array(0) : node.content;
    let updated = old;
    if (section.hunks !== undefined) {
      updated = patchText(old, section.hunks);
    } else if (section.binary !== undefined) {
      if (!bytesEqual(section.binary.reverse, old)) throw badFormat("a reverse binary literal is not the content before");
      updated = section.binary.forward;
    }
    if (section.op === "delete") {
      if (updated.length > 0) throw badFormat("a deletion leaves content behind");
      node = null;
      continue;
    }
    node = { mode: section.newMode!, content: updated };
  }
  return node;
}

/**
 * Why the target of a link the diff writes leaves the root or names .git (or an alias of it,
 * isGitAlias), or cannot be a link's target at all (a NUL byte); undefined when not (step 8).
 */
function linkProblem(path: string, target: Uint8Array): string | undefined {
  let text: string;
  try {
    text = fatalDecoder.decode(target);
  } catch {
    return "would become a link whose target is not UTF-8";
  }
  if (target.includes(0)) return "would become a link whose target contains a NUL byte";
  if (text === "" || text.startsWith("/")) return "would become a link with an empty or absolute target";
  const resolved = path.split("/").slice(0, -1);
  for (const segment of text.split("/")) {
    if (segment === "" || segment === ".") continue;
    if (segment === "..") {
      if (resolved.length === 0) return "would become a link that leads outside the directory";
      resolved.pop();
      continue;
    }
    if (isGitAlias(segment)) return "would become a link into .git";
    resolved.push(segment);
  }
  return undefined;
}

function errorCode(error: unknown): string | undefined {
  return typeof error === "object" && error !== null ? ((error as { code?: unknown }).code as string | undefined) : undefined;
}

function tooLarge(path: string, size: number): ReinsError {
  return fileError(VerifiedDiffReason.TooLarge, path, `is larger than ${MAX_VERIFIED_FILE} bytes`, { limit: MAX_VERIFIED_FILE, size });
}

/** The current state of path under root, read without following links (step 4). */
async function readNode(root: string, path: string): Promise<VNode | null> {
  const parts = path.split("/");
  let at = root;
  for (const part of parts.slice(0, -1)) {
    at = nodePath.join(at, part);
    let info;
    try {
      info = await fs.lstat(at);
    } catch (error) {
      if (errorCode(error) === "ENOENT") return null;
      throw error;
    }
    if (!info.isDirectory()) throw fileError(VerifiedDiffReason.BadPath, path, "lies beneath a file or a link");
  }
  const full = nodePath.join(root, ...parts);
  let info;
  try {
    info = await fs.lstat(full, { bigint: true });
  } catch (error) {
    if (errorCode(error) === "ENOENT") return null;
    throw error;
  }
  if (info.isDirectory()) throw fileError(VerifiedDiffReason.BadPath, path, "is a directory");
  if (info.isSymbolicLink()) {
    let target = await fs.readlink(full, { encoding: "buffer" });
    if (process.platform === "win32") target = Buffer.from(target.toString("utf8").replaceAll("\\", "/"), "utf8");
    return { mode: VerifiedMode.Link, content: new Uint8Array(target.buffer, target.byteOffset, target.byteLength) };
  }
  if (!info.isFile()) throw fileError(VerifiedDiffReason.NotRegular, path, "is not a regular file, a directory or a symbolic link");
  if (info.size > BigInt(MAX_VERIFIED_FILE)) throw tooLarge(path, Number(info.size));
  const flags = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0);
  const handle = await fs.open(full, flags);
  const chunks: Uint8Array[] = [];
  let size = 0;
  try {
    const opened = await handle.stat({ bigint: true });
    if (opened.dev !== info.dev || opened.ino !== info.ino || !opened.isFile()) {
      throw Object.assign(new Error(`${full} changed while the verified diff was checked`), { code: "EAGAIN" });
    }
    while (size <= MAX_VERIFIED_FILE) {
      const buffer = Buffer.alloc(Math.min(1 << 20, MAX_VERIFIED_FILE + 1 - size));
      const { bytesRead } = await handle.read(buffer, 0, buffer.length, null);
      if (bytesRead === 0) break;
      chunks.push(buffer.subarray(0, bytesRead));
      size += bytesRead;
    }
  } finally {
    await handle.close();
  }
  if (size > MAX_VERIFIED_FILE) throw tooLarge(path, size);
  const content = Buffer.concat(chunks);
  // Windows has no executable bit: a file there reads as 100644.
  const executable = process.platform !== "win32" && (Number(info.mode) & 0o100) !== 0;
  return { mode: executable ? VerifiedMode.Executable : VerifiedMode.File, content: new Uint8Array(content.buffer, content.byteOffset, content.byteLength) };
}

function hook(kind: string, path: string): void {
  internals.writeHook?.(kind, path);
}

/**
 * Checks, immediately before a write, that root and the first depth segments of path under it are
 * still directories and not symbolic links: step 4 checked them, but another process may have
 * replaced one since, and a write through the link would land wherever it leads (outside the root,
 * or in .git). Otherwise: bad_path with data.file. Like reins-tools' host applier, which resolves
 * each directory again before it writes, this narrows the window to the moment between the check
 * and the system call; without openat, which Node does not offer, it cannot close it.
 */
async function checkChain(root: string, path: string, depth: number): Promise<void> {
  const parts = path.split("/");
  let at = root;
  for (let index = 0; ; index++) {
    let info;
    try {
      info = await fs.lstat(at);
    } catch (error) {
      if (errorCode(error) !== "ENOENT") throw error;
    }
    if (info === undefined || !info.isDirectory()) {
      throw fileError(VerifiedDiffReason.BadPath, path, "lies beneath a directory that was replaced (by a link, a file or nothing) while the diff was written");
    }
    if (index === depth) return;
    at = nodePath.join(at, parts[index]!);
  }
}

/** The number of directories above a path of the diff. */
function depthOf(path: string): number {
  return path.split("/").length - 1;
}

/** Writes node to a new temporary file or link in directory and returns its name. */
async function writeTemporary(directory: string, node: VNode): Promise<string> {
  for (let attempt = 0; ; attempt++) {
    const name = nodePath.join(directory, TEMP_PREFIX + randomBytes(8).toString("hex"));
    try {
      if (node.mode === VerifiedMode.Link) {
        let target = fatalDecoder.decode(node.content);
        if (process.platform === "win32") target = target.replaceAll("/", "\\");
        await fs.symlink(target, name);
        return name;
      }
      const handle = await fs.open(name, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL, 0o600);
      try {
        await handle.writeFile(node.content);
        await handle.chmod(node.mode === VerifiedMode.Executable ? 0o755 : 0o644);
        await handle.sync();
      } catch (error) {
        await handle.close().catch(() => undefined);
        await fs.unlink(name).catch(() => undefined);
        throw error;
      }
      try {
        await handle.close();
      } catch (error) {
        await fs.unlink(name).catch(() => undefined);
        throw error;
      }
      return name;
    } catch (error) {
      if (errorCode(error) !== "EEXIST" || attempt === 16) throw error;
    }
  }
}

/**
 * Flushes a directory's entries. A directory a later deletion removed, and a file system that
 * cannot flush directories, are not errors.
 */
async function syncDirectory(directory: string): Promise<void> {
  let handle;
  try {
    handle = await fs.open(directory, constants.O_RDONLY);
  } catch (error) {
    if (errorCode(error) === "ENOENT") return;
    throw error;
  }
  try {
    await handle.sync();
  } catch (error) {
    if (!["EINVAL", "ENOTSUP", "EOPNOTSUPP", "EBADF"].includes(errorCode(error) ?? "")) throw error;
  } finally {
    await handle.close();
  }
}

/** What applyTo writes once every check passed (step 9). */
class Plan {
  readonly root: string;
  readonly entries: Entry[];
  readonly updated: (VNode | null)[];

  constructor(root: string, entries: Entry[], updated: (VNode | null)[]) {
    this.root = root;
    this.entries = entries;
    this.updated = updated;
  }

  async write(): Promise<void> {
    let temporaries: { name: string; target: string; path: string }[] = [];
    const created: string[] = []; // directories this application created, outermost first
    const cleanup = async () => {
      for (const { name } of temporaries) await fs.unlink(name).catch(() => undefined);
      for (const directory of [...created].reverse()) await fs.rmdir(directory).catch(() => undefined);
    };
    const touched = new Set<string>();
    try {
      for (const [index, entry] of this.entries.entries()) {
        const node = this.updated[index]!;
        if (node === null) continue;
        const target = nodePath.join(this.root, ...entry.path.split("/"));
        const parent = nodePath.dirname(target);
        await this.mkdirs(entry.path, created);
        touched.add(parent);
        hook("temporary", parent);
        await checkChain(this.root, entry.path, depthOf(entry.path));
        temporaries.push({ name: await writeTemporary(parent, node), target, path: entry.path });
      }
    } catch (error) {
      await cleanup();
      throw error;
    }
    for (const [index, { name, target, path }] of temporaries.entries()) {
      try {
        hook("rename", target);
        await checkChain(this.root, path, depthOf(path));
        await fs.rename(name, target);
      } catch (error) {
        // The temporaries not renamed yet go; a directory that now holds a renamed path is not
        // empty and stays.
        temporaries = temporaries.slice(index);
        await cleanup();
        throw error;
      }
    }
    for (const [index, entry] of this.entries.entries()) {
      if (this.updated[index] !== null) continue;
      const target = nodePath.join(this.root, ...entry.path.split("/"));
      hook("remove", target);
      let depth = depthOf(entry.path);
      await checkChain(this.root, entry.path, depth);
      try {
        await fs.unlink(target);
      } catch (error) {
        if (errorCode(error) !== "ENOENT") throw error;
      }
      // Directories the deletion leaves empty go too, up to (not including) the root; the first
      // one that stays is synced.
      let parent = nodePath.dirname(target);
      for (; depth > 0; depth--) {
        try {
          await checkChain(this.root, entry.path, depth - 1);
          await fs.rmdir(parent);
        } catch {
          break;
        }
        parent = nodePath.dirname(parent);
      }
      touched.add(parent);
    }
    if (process.platform === "win32") return; // directories cannot be flushed there
    for (const directory of [...touched].sort()) await syncDirectory(directory);
  }

  /**
   * Creates the missing directories above path below the root (mode 0755), outermost first,
   * recording each. Each one that exists must be a directory, and each one above a directory it
   * creates is checked again just before (checkChain).
   */
  async mkdirs(path: string, created: string[]): Promise<void> {
    const parts = path.split("/");
    let at = this.root;
    for (let depth = 1; depth < parts.length; depth++) {
      at = nodePath.join(at, parts[depth - 1]!);
      let info;
      try {
        info = await fs.lstat(at);
      } catch (error) {
        if (errorCode(error) !== "ENOENT") throw error;
      }
      if (info !== undefined) {
        if (!info.isDirectory()) {
          throw fileError(VerifiedDiffReason.BadPath, path, "lies beneath a directory that was replaced (by a link or a file) while the diff was written");
        }
        continue;
      }
      hook("mkdir", at);
      await checkChain(this.root, path, depth - 1);
      await fs.mkdir(at, 0o755);
      created.push(at);
    }
  }
}

const PARSED = Symbol("parsed");

/**
 * A parsed verified diff (protocol section 5.6). Parse one with VerifiedDiff.parse, or read one of
 * a run's results with Run.verifiedDiff; then check or applyTo a directory.
 */
export class VerifiedDiff {
  /** The revision the diff applies to; "" for the empty diff (no change). */
  readonly baseRevision: string;
  /** The revision the diff produces; "" for the empty diff. */
  readonly revision: string;
  /** Its reins-file lines, in order: every path it changes. */
  readonly files: readonly VerifiedFile[];
  readonly #entries: Entry[];

  private constructor(token: symbol, baseRevision: string, revision: string, entries: Entry[]) {
    if (token !== PARSED) throw new TypeError("a VerifiedDiff comes from VerifiedDiff.parse or Run.verifiedDiff");
    this.baseRevision = baseRevision;
    this.revision = revision;
    this.#entries = entries;
    this.files = Object.freeze(
      entries.map((entry) =>
        Object.freeze({
          path: entry.path,
          base: entry.base?.digest ?? null,
          result: entry.result?.digest ?? null,
          baseMode: entry.base?.mode ?? null,
          resultMode: entry.result?.mode ?? null,
        }),
      ),
    );
  }

  /**
   * Checks a verified diff's text: its header lines, its paths and its body (steps 1 to 3 of
   * section 5.6). A refusal is a ReinsError with code validation_failed, data.stage "input" and
   * data.reason "bad_format", or "bad_path" with data.file. Besides .git, step 2 refuses every
   * segment NTFS or HFS+ reads as .git (GIT~1, .git., .git:x, .g\u200cit), on every platform, as
   * reins-tools does. The empty text is the diff of no change.
   */
  static parse(text: Uint8Array | string): VerifiedDiff {
    let decoded: string;
    if (typeof text === "string") {
      if (!text.isWellFormed()) throw badFormat("the text is not UTF-8");
      decoded = text;
    } else {
      try {
        decoded = fatalDecoder.decode(text);
      } catch {
        throw badFormat("the text is not UTF-8");
      }
    }
    if (decoded === "") return new VerifiedDiff(PARSED, "", "", []);
    if (!decoded.endsWith("\n")) throw badFormat("the text does not end with a line feed");
    const lines = decoded.slice(0, -1).split("\n");
    if (!lines[0]!.startsWith("reins-diff: ")) throw badFormat("the first line is not a reins-diff line");
    const head = jsonLine(lines[0]!.slice("reins-diff: ".length), ["version", "base_revision", "revision"]);
    const version = head["version"];
    if (!(version instanceof JsonNumber) || version.text !== "1") throw badFormat("the reins-diff version is not 1");
    const baseRevision = head["base_revision"];
    const revision = head["revision"];
    if (typeof baseRevision !== "string" || typeof revision !== "string" || !REVISION.test(baseRevision) || !REVISION.test(revision)) {
      throw badFormat("base_revision and revision are not revision identifiers");
    }
    const entries: Entry[] = [];
    let at = 1;
    for (; at < lines.length && lines[at]!.startsWith("reins-file: "); at++) {
      const line = jsonLine(lines[at]!.slice("reins-file: ".length), ["path", "base", "result", "base_mode", "result_mode"]);
      const path = line["path"];
      if (typeof path !== "string") throw badFormat("a reins-file path is not a string");
      const base = side(line, "base", "base_mode");
      const result = side(line, "result", "result_mode");
      if (base === null && result === null) throw badFormat("a reins-file line with neither a base nor a result");
      if (sameState(base, result)) throw badFormat("a reins-file line that changes nothing");
      const previous = entries[entries.length - 1];
      if (previous !== undefined && utf8Compare(previous.path, path) >= 0) {
        throw badFormat("the reins-file paths are not in strictly increasing byte order");
      }
      entries.push({ path, base, result, sections: [] });
    }
    if (entries.length === 0) throw badFormat("no reins-file line");
    if (at >= lines.length || lines[at] !== "") throw badFormat("the reins-file lines are not followed by one empty line");
    for (const entry of entries) {
      // step 2
      const problem = pathProblem(entry.path);
      if (problem !== undefined) throw fileError(VerifiedDiffReason.BadPath, entry.path, problem);
    }
    const reader = new Reader(lines, at + 1); // step 3
    for (const entry of entries) readSections(reader, entry);
    if (reader.peek() !== undefined) {
      throw badFormat("the body has lines after the last section, or a section of a path no reins-file line lists");
    }
    return new VerifiedDiff(PARSED, baseRevision, revision, entries);
  }

  /**
   * Runs every check of applyTo on the directory (section 5.6, steps 4 to 8) without writing
   * anything: it resolves exactly when applyTo would write. After an interrupted applyTo it
   * reports, as stale_revision, the paths already written.
   */
  async check(directory: string): Promise<void> {
    await this.#prepare(directory);
  }

  /**
   * Applies the diff to the directory, the root, which may be a symbolic link (it is resolved
   * once), with the algorithm of section 5.6. Nothing is written unless every check passes:
   *
   * - a path that lies beneath a file or a symbolic link, or that is a directory, is refused with
   *   validation_failed, data.reason "bad_path" and data.file; a pipe, a socket or a device at a
   *   path with "not_regular"; a file larger than MAX_VERIFIED_FILE with "too_large" (data.limit,
   *   data.size);
   * - when any path does not have its base digest and mode, stale_revision with data.paths (every
   *   such path, in the order of the diff) and data.expected (baseRevision);
   * - a patch that does not apply exactly, "bad_format"; a result that does not have its stated
   *   digest and mode, "digest_mismatch" with data.file;
   * - a path written beneath a symbolic link of the result, or a link whose target leaves the root,
   *   names .git or a name NTFS or HFS+ reads as .git, or contains a NUL byte, "bad_path";
   * - on Windows, a symbolic link the diff would create, "links_unsupported", and a path that
   *   cannot be a Windows file name, "windows_name", both with data.file.
   *
   * Then each new file is written to a temporary file in its directory (mode exactly 0644 or
   * 0755) and flushed, each link created as a temporary link, every temporary renamed into place,
   * deleted paths removed last (with the directories that leaves empty) and the directories
   * synced. Just before each of these writes the directories above its path are checked again:
   * one that another process replaced by a symbolic link or a file meanwhile stops the application
   * there with "bad_path", so that no write goes through it. Each path is replaced atomically, the
   * diff as a whole is not: after an interruption, applying it again fails with stale_revision
   * naming the paths already written. An I/O error rejects as the Node error it is.
   */
  async applyTo(directory: string): Promise<void> {
    const plan = await this.#prepare(directory);
    if (plan !== undefined) await plan.write();
  }

  /** Steps 4 to 8; undefined when there is nothing to write. */
  async #prepare(directory: string): Promise<Plan | undefined> {
    const entries = this.#entries;
    if (entries.length === 0) return undefined;
    if (internals.windows) {
      for (const entry of entries) {
        const problem = windowsNameProblem(entry.path);
        if (problem !== undefined) throw fileError(VerifiedDiffReason.WindowsName, entry.path, problem);
      }
    }
    const root = await fs.realpath(nodePath.resolve(directory));
    if (!(await fs.stat(root)).isDirectory()) {
      throw Object.assign(new Error(`a verified diff applies to a directory, not ${root}`), { code: "ENOTDIR", path: root });
    }
    const current: (VNode | null)[] = [];
    for (const entry of entries) current.push(await readNode(root, entry.path)); // step 4
    const stale = entries.filter((entry, index) => !sameState(stateOf(current[index]!), entry.base)).map((entry) => entry.path); // step 5
    if (stale.length > 0) {
      throw new ReinsError("stale_revision", `the directory is not at the diff's base revision ${this.baseRevision}: ${stale.join(", ")} differ`, {
        data: { paths: stale, expected: this.baseRevision },
      });
    }
    const updated = entries.map((entry, index) => applySections(current[index]!, entry.sections)); // step 6
    entries.forEach((entry, index) => {
      // step 7
      if (!sameState(stateOf(updated[index]!), entry.result)) {
        throw fileError(VerifiedDiffReason.DigestMismatch, entry.path, "does not get its result digest");
      }
    });
    const written = new Set(entries.filter((_, index) => updated[index] !== null).map((entry) => entry.path));
    entries.forEach((entry, index) => {
      // step 8
      const node = updated[index]!;
      if (node === null) return;
      const parts = entry.path.split("/");
      for (let depth = 1; depth < parts.length; depth++) {
        // Step 4 refused every file or link of the current tree above a path of the diff, so a
        // file or link above it in the after-tree is one the diff writes.
        if (written.has(parts.slice(0, depth).join("/"))) {
          throw fileError(VerifiedDiffReason.BadPath, entry.path, "lies beneath a file or a link of the result");
        }
      }
      if (node.mode === VerifiedMode.Link) {
        const problem = linkProblem(entry.path, node.content);
        if (problem !== undefined) throw fileError(VerifiedDiffReason.BadPath, entry.path, problem);
      }
    });
    if (internals.windows) {
      entries.forEach((entry, index) => {
        if (updated[index]?.mode === VerifiedMode.Link) {
          throw fileError(VerifiedDiffReason.LinksUnsupported, entry.path, "would become a symbolic link, which this applier does not create on Windows");
        }
      });
    }
    return new Plan(root, entries, updated);
  }
}

/** VerifiedDiff.parse. */
export function parseVerifiedDiff(text: Uint8Array | string): VerifiedDiff {
  return VerifiedDiff.parse(text);
}

/**
 * The verified diff of one of a run's results, read as content: the content must have the
 * reference's digest and size when it states them, and a diff that is not empty must lead from
 * the reference's base revision to its revision; otherwise validation_failed with data.reason
 * "digest_mismatch" or "bad_format" and data.ref.
 */
export function verifiedDiffOf(content: Uint8Array, ref: DiffRef): VerifiedDiff {
  if (
    (ref.digest !== undefined && ref.digest !== "" && digestOf(content) !== ref.digest) ||
    (ref.bytes !== undefined && ref.bytes !== null && content.length !== ref.bytes)
  ) {
    throw refusal(VerifiedDiffReason.DigestMismatch, `the diff ${ref.ref} does not have the digest and size its reference states`, { ref: ref.ref });
  }
  const diff = VerifiedDiff.parse(content);
  if (diff.files.length > 0 && (diff.baseRevision !== ref.base_revision || diff.revision !== ref.revision)) {
    throw badFormat(
      `the diff ${ref.ref} leads from ${diff.baseRevision} to ${diff.revision}, its reference from ${ref.base_revision} to ${ref.revision}`,
    ).withData("ref", ref.ref);
  }
  return diff;
}
