// Shared poster data-URL cache: one `get_poster_data_url` IPC call per
// distinct poster path, with in-flight dedupe so concurrent mounts of the
// same card share one fetch. Visible-window prefetching goes through the
// batched `get_poster_data_urls` command (one IPC call per window).
// Entries are capped (FIFO) so a huge library cannot grow the cache
// without bound; `clearPosterDataUrlCache` runs on library reload so a
// fetch started before a reload cannot poison the fresh library.
import { invoke } from "@tauri-apps/api/core";

const MAX_POSTER_CACHE_ENTRIES = 256;

const resolved = new Map<string, string>();
const inflight = new Map<string, Promise<string | null>>();
const failed = new Set<string>();

// The Tauri invoke used for resolution. Injectable so tests can pass a
// fake transport without module mocking; production callers use the default.
export type PosterInvoke = (
  command: string,
  args: Record<string, unknown>,
) => Promise<unknown>;

function remember(path: string, dataUrl: string): void {
  if (resolved.has(path)) return;
  if (resolved.size >= MAX_POSTER_CACHE_ENTRIES) {
    const oldest = resolved.keys().next().value;
    if (oldest !== undefined) resolved.delete(oldest);
  }
  resolved.set(path, dataUrl);
}

export function getCachedPosterDataUrl(path: string): string | undefined {
  return resolved.get(path);
}

/** Resolve one poster through the cache (single-item IPC on a miss). */
export function getPosterDataUrl(
  path: string,
  invokeFn: PosterInvoke = invoke as PosterInvoke,
): Promise<string | null> {
  const cached = resolved.get(path);
  if (cached !== undefined) return Promise.resolve(cached);
  if (failed.has(path)) return Promise.resolve(null);
  const pending = inflight.get(path);
  if (pending) return pending;
  const request = (invokeFn("get_poster_data_url", { path }) as Promise<string>)
    .then((value) => {
      remember(path, value);
      return value as string | null;
    })
    .catch(() => {
      failed.add(path);
      return null;
    })
    .finally(() => {
      inflight.delete(path);
    });
  inflight.set(path, request);
  return request;
}

/**
 * Resolve a whole visible window in one batched IPC call. Paths already
 * cached, failed, or in flight are skipped; the rest resolve together.
 */
export async function prefetchPosterDataUrls(
  paths: readonly (string | null | undefined)[],
  invokeFn: PosterInvoke = invoke as PosterInvoke,
): Promise<void> {
  const missing: string[] = [];
  const seen = new Set<string>();
  for (const path of paths) {
    if (!path || seen.has(path)) continue;
    seen.add(path);
    if (resolved.has(path) || failed.has(path) || inflight.has(path)) continue;
    missing.push(path);
  }
  if (missing.length === 0) return;
  try {
    const results = (await invokeFn("get_poster_data_urls", {
      paths: missing,
    })) as Record<string, string>;
    for (const [path, dataUrl] of Object.entries(results)) {
      remember(path, dataUrl);
    }
    for (const path of missing) {
      if (!(path in results)) failed.add(path);
    }
  } catch {
    // Prefetch is best-effort: individual cards fall back to single-item
    // resolution (or the placeholder) if the batch call fails.
  }
}

export function clearPosterDataUrlCache(): void {
  resolved.clear();
  inflight.clear();
  failed.clear();
}
