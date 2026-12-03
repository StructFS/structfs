// The network worker's entry point (the package's `net-worker` subpath):
// started as a worker, it serves the page's network (net-remote.ts
// `serveNetwork`) — on a browser worker scope, or in a Node worker started
// with `workerData: "structfs-network"`. Only this module has that side
// effect, so it is started, never imported: the page's handle on it,
// `RemoteNetwork`, lives in net-remote.ts.

import { serveNetwork, type PortLike } from "./net-remote.ts";

const scope = globalThis as { WorkerGlobalScope?: unknown; process?: unknown };
if (typeof scope.WorkerGlobalScope === "function" && self instanceof (scope.WorkerGlobalScope as typeof Object)) {
  serveNetwork(self as unknown as PortLike);
} else if (typeof scope.process === "object") {
  const node = await import(/* webpackIgnore: true */ /* @vite-ignore */ "node:worker_threads");
  if (node.parentPort !== null && node.workerData === "structfs-network") {
    serveNetwork(node.parentPort as unknown as PortLike);
  }
}
