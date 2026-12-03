// A live instance keeps Node alive (zaqaru prototype, problem 6): a script
// whose only work is an instance — held, or idle until a far deadline —
// does not exit under it, and `ManagementStore.close()` ends it, letting
// the script exit by itself.

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("./keep-alive-script.ts", import.meta.url));

const run = (mode: string): Promise<{ code: number | null; stdout: string; stderr: string }> =>
  new Promise((resolve) => {
    execFile(process.execPath, [script, mode], { timeout: 60_000 }, (error, stdout, stderr) => {
      resolve({ code: error === null ? 0 : ((error as { code?: number }).code ?? null), stdout, stderr });
    });
  });

for (const mode of ["held", "idle", "stopped"]) {
  test(`an instance ${mode} keeps the script alive until the store is closed`, async () => {
    const { code, stdout, stderr } = await run(mode);
    assert.deepEqual(stdout.trim().split("\n"), ["alive", "ended"], stderr);
    assert.equal(code, 0, stderr);
  });
}
