import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";

// F7 long-term: the library endpoint is paginated (limit/offset + total) and
// search runs on the backend with a LIMIT. These contract tests pin the
// wiring without needing a running Tauri backend.
test("library page endpoint returns items plus total and hasMore", () => {
  const backend = fs.readFileSync("src-tauri/src/library_page.rs", "utf8");
  assert.match(backend, /pub struct MediaItemsPage/);
  assert.match(backend, /pub total: i64/);
  assert.match(backend, /pub has_more: bool/);
  assert.match(backend, /pub fn get_media_items_page_data/);
  assert.match(backend, /SELECT COUNT\(\*\) FROM media_items/);
  assert.match(backend, /#\[tauri::command\]\npub fn get_media_items_page/);
});

test("server-side search is capped and escapes LIKE wildcards", () => {
  const backend = fs.readFileSync("src-tauri/src/library_page.rs", "utf8");
  assert.match(backend, /pub fn search_media_limited_data/);
  assert.match(backend, /ORDER BY title LIMIT \?2/);
  assert.match(backend, /ESCAPE '\\\\'/);
  assert.match(backend, /#\[tauri::command\]\npub fn search_library/);
  // The legacy uncapped search_media command in db.rs is untouched.
  const legacy = fs.readFileSync("src-tauri/src/db.rs", "utf8");
  assert.match(legacy, /pub fn search_media\(state: State<AppState>, query: String\)/);
});

test("get_media_item_by_id selects the requested row directly", () => {
  const backend = fs.readFileSync("src-tauri/src/library_page.rs", "utf8");
  assert.match(backend, /SELECT \* FROM media_items WHERE id = \?1/);
  assert.match(backend, /#\[tauri::command\]\npub fn get_media_item_by_id/);
});

test("library page commands are registered in the Tauri handler", () => {
  const lib = fs.readFileSync("src-tauri/src/lib.rs", "utf8");
  assert.match(lib, /mod library_page;/);
  assert.match(lib, /library_page::get_media_items_page,/);
  assert.match(lib, /library_page::search_library,/);
  assert.match(lib, /library_page::get_media_item_by_id,/);
});

test("HomeTab pages through the page endpoint and searches server-side", () => {
  const home = fs.readFileSync("src/components/tabs/HomeTab.tsx", "utf8");
  assert.match(home, /"get_media_items_page"/);
  assert.match(home, /"search_library"/);
  assert.match(home, /buildLibrarySearchRequest/);
  assert.match(home, /serverSearchItems/);
  // No paged load through the bare array endpoint remains, and the old
  // client-side title filter (which only ever saw loaded pages) is gone.
  assert.doesNotMatch(home, /"get_media_items",/);
  assert.doesNotMatch(home, /item\.title\.toLowerCase\(\)\.includes\(q\)/);
});

test("server search test file is wired into the npm test scripts", () => {
  const pkg = JSON.parse(fs.readFileSync("package.json", "utf8"));
  assert.match(pkg.scripts.test, /tests\/libraryPaginationSearch\.test\.mjs/);
  assert.match(pkg.scripts["test:all"], /tests\/libraryPaginationSearch\.test\.mjs/);
});
