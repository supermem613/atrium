import type { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { RootsListChangedNotificationSchema } from "@modelcontextprotocol/sdk/types.js";
import { fileURLToPath } from "node:url";

export function attachClientRootsTracker(
  server: McpServer,
  options?: { requestTimeoutMs?: number },
): () => Promise<string | undefined> {
  let cachedRoot: string | undefined;
  let dirty = true;
  let inFlight: Promise<string | undefined> | undefined;
  let inFlightGeneration = 0;
  let refreshGeneration = 0;

  const refreshRoots = (): Promise<string | undefined> => {
    if (inFlight !== undefined && inFlightGeneration === refreshGeneration) {
      return inFlight;
    }

    const generation = refreshGeneration;
    const promise = (async () => {
      try {
        const result = await server.server.listRoots(undefined, {
          timeout: options?.requestTimeoutMs ?? 500,
        });
        const firstFileRoot = result.roots.find((root) => root.uri.startsWith("file:"));
        if (generation === refreshGeneration) {
          if (firstFileRoot !== undefined) {
            cachedRoot = fileURLToPath(firstFileRoot.uri);
          } else {
            cachedRoot = undefined;
          }
          dirty = false;
        }
      } catch {
        // Retain the last successful root if roots are unavailable or slow.
      }
      return cachedRoot;
    })();
    inFlight = promise;
    inFlightGeneration = generation;
    void promise.then(() => {
      if (inFlight === promise) {
        inFlight = undefined;
      }
    });
    return promise;
  };

  const existingOnInitialized = server.server.oninitialized;
  server.server.oninitialized = () => {
    existingOnInitialized?.();
    dirty = true;
    if (server.server.getClientCapabilities()?.roots !== undefined) {
      void refreshRoots();
    }
  };

  server.server.setNotificationHandler(RootsListChangedNotificationSchema, () => {
    dirty = true;
    refreshGeneration += 1;
    void refreshRoots();
  });

  return async (): Promise<string | undefined> => {
    if (server.server.getClientCapabilities()?.roots === undefined) {
      return undefined;
    }
    if (dirty || cachedRoot === undefined) {
      await refreshRoots();
    }
    return cachedRoot;
  };
}
