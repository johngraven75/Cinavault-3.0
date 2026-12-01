export const LIBRARY_PAGE_SIZE = 240;

export interface LibraryPageRequest {
  [key: string]: unknown;
  mediaType?: string;
  limit: number;
  offset: number;
}

interface BuildLibraryPageRequestOptions {
  mediaType?: string;
  pageSize?: number;
  offset?: number;
}

interface MediaIdentity {
  id?: number | null;
  file_path?: string | null;
}

export function buildLibraryPageRequest({
  mediaType,
  pageSize = LIBRARY_PAGE_SIZE,
  offset = 0,
}: BuildLibraryPageRequestOptions): LibraryPageRequest {
  const request: LibraryPageRequest = {
    limit: pageSize,
    offset: Math.max(0, offset),
  };

  if (mediaType && mediaType !== "all") {
    request.mediaType = mediaType;
  }

  return request;
}

export function hasMoreLibraryPages<T>(
  page: T[],
  pageSize = LIBRARY_PAGE_SIZE,
): boolean {
  return page.length >= pageSize;
}

export function shouldAutoLoadNextLibraryPage<T>(
  page: T[],
  pageSize = LIBRARY_PAGE_SIZE,
): boolean {
  return hasMoreLibraryPages(page, pageSize);
}

export function mergeLibraryPage<T extends MediaIdentity>(
  current: T[],
  next: T[],
): T[] {
  const seen = new Set<string>();
  const merged: T[] = [];

  for (const item of [...current, ...next]) {
    const key = libraryItemKey(item);
    if (seen.has(key)) continue;
    seen.add(key);
    merged.push(item);
  }

  return merged;
}

/** Stable dedupe key for one library item (id wins, file path otherwise). */
export function libraryItemKey(item: MediaIdentity): string {
  return item.id != null ? `id:${item.id}` : `path:${item.file_path ?? ""}`;
}

/**
 * Incremental merge: the caller owns one `Set` for the whole library load
 * and only the incoming page is scanned, so repeated auto-loads cost O(page)
 * instead of rebuilding a set over every loaded item per page (O(n^2) over
 * the full auto-compile). Returns the items from `next` that were not seen
 * before; the caller appends them to the loaded list.
 */
export function mergeLibraryPageIncremental<T extends MediaIdentity>(
  next: T[],
  seen: Set<string>,
): T[] {
  const fresh: T[] = [];
  for (const item of next) {
    const key = libraryItemKey(item);
    if (seen.has(key)) continue;
    seen.add(key);
    fresh.push(item);
  }
  return fresh;
}

/** Build a dedupe set for an already-loaded list (once per load, not per page). */
export function libraryMergeStateFor<T extends MediaIdentity>(
  current: T[],
): Set<string> {
  return new Set(current.map((item) => libraryItemKey(item)));
}

/**
 * How many pages the library may auto-compile past the first page before
 * the user has to ask for more with "Load Next". Auto-compiling the whole
 * library on open turned every HomeTab mount into a full-library fetch.
 */
export const MAX_AUTO_LOAD_PAGES = 2;
