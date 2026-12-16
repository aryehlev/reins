// A TypeScript controller worker for the mixed-language tests: a script that reads a file with
// the built-in workspace.read, counts it with text.stats (served by a Python tool worker in
// bindings/typescript/test/mixed.test.ts) and writes the counts next to it with workspace.write.

import { script } from "../../src/index.ts";
import { serve } from "../../src/worker.ts";

interface Read {
  content: string;
  digest: string;
}
interface Stats {
  lines: number;
  words: number;
  served_by: string;
}

const countFile = script(async (ctx) => {
  const { path } = ctx.task as { path: string };
  const read = (await ctx.tool("workspace.read", { path })).value as unknown as Read;
  const stats = await ctx.tool("text.stats", { text: read.content });
  const counts = stats.value as unknown as Stats;
  const target = `${path}.stats`;
  const written = await ctx.tool("workspace.write", { path: target, content: `${counts.lines} ${counts.words}\n`, base_hash: null });
  await ctx.emit("x_mixed.counted", { path, served_by: counts.served_by });
  if (stats.evidence === null || !stats.evidence.some((item) => item.name === "stats" && item.passed)) {
    return ctx.blocked("text.stats reported no passing stats evidence", { evidence: stats.evidence });
  }
  return ctx.success({
    path: target,
    lines: counts.lines,
    words: counts.words,
    served_by: counts.served_by,
    change: (written.value as { change: string }).change,
  });
});

await serve({ controllers: { count_file: countFile }, name: "mixed-controller-worker" });
