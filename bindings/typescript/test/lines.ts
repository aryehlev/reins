// The lines of a stream, ended by "\n" only, as the protocol has them. node:readline is no use here: from
// Node 24 on it also ends a line at U+2028 and U+2029, which a JSON string may hold as they are.

import type { Readable } from "node:stream";

export async function* readLines(stream: Readable): AsyncGenerator<string> {
  stream.setEncoding("utf8");
  let rest = "";
  for await (const chunk of stream) {
    const lines = (rest + (chunk as string)).split("\n");
    rest = lines.pop()!;
    yield* lines;
  }
  if (rest !== "") yield rest;
}
