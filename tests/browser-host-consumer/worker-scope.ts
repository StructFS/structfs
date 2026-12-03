// Importing the package root has no side effects, even in a browser
// worker: an embedder running a ManagementStore in its own web worker must
// not find the network worker's server (or anything else) listening on its
// scope. Only the `worker` and `net-worker` subpath entries serve, and they
// are started, never imported.
//
// Run by scripts/check-browser-package.sh, in a process of its own (the
// simulated scope must exist before the package is first evaluated):
//
//   node worker-scope.ts

import assert from "node:assert/strict";

/// A browser worker's global scope, as far as a module could touch it.
class WorkerGlobalScope {
  listeners: unknown[] = [];
  posted: unknown[] = [];
  onmessage: unknown = null;
  addEventListener(_type: string, listener: unknown): void {
    this.listeners.push(listener);
  }
  postMessage(message: unknown): void {
    this.posted.push(message);
  }
}

const scope = new WorkerGlobalScope();
const globals = globalThis as Record<string, unknown>;
globals["WorkerGlobalScope"] = WorkerGlobalScope;
globals["self"] = scope;

const pkg = await import("featherweight-browser-host");
assert.equal(typeof pkg.ManagementStore, "function");
assert.equal(typeof pkg.RemoteNetwork, "function");
await new Promise((resolve) => setTimeout(resolve, 10));
assert.deepEqual(scope.listeners, [], "importing the root registered a listener on the worker scope");
assert.equal(scope.onmessage, null, "importing the root set the worker scope's onmessage");
assert.deepEqual(scope.posted, [], "importing the root posted from the worker scope");

console.log("featherweight-browser-host worker scope: ok");
