import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";

// F9 startup: the window must show before slow work finishes. The backend
// setup must not run the winget repair synchronously, and the frontend must
// set the title before plugin init / media-tool checks, with progress
// surfaced at each milestone.
test("backend setup defers the media-tool repair to a background thread", () => {
  const lib = fs.readFileSync("src-tauri/src/lib.rs", "utf8");
  assert.ok(
    lib.includes(
      "std::thread::spawn(|| match media_tools::ensure_media_tools() {",
    ),
    "media-tool repair must run on a spawned thread, not in setup",
  );
  // No synchronous repair call remains in setup: the only other
  // ensure_media_tools reference is the command registration.
  const calls = lib.match(/media_tools::ensure_media_tools/g) || [];
  assert.equal(calls.length, 2);
});

test("backend setup logs a timing line per startup stage", () => {
  const lib = fs.readFileSync("src-tauri/src/lib.rs", "utf8");
  for (const stage of [
    "app directories ready",
    "database opened",
    "hugging-face credential restore checked",
    "metadata providers initialized",
    "remote connectivity configured",
    "media-tools repair deferred to a background thread",
  ]) {
    assert.ok(lib.includes(`"${stage}"`), `missing timing stage: ${stage}`);
  }
  assert.match(lib, /fn log_startup_stage/);
  assert.match(lib, /let setup_started = Instant::now\(\);/);
});

test("frontend sets the title before plugin init and reports progress", () => {
  const app = fs.readFileSync("src/App.tsx", "utf8");
  assert.match(app, /cinavault:startup-progress/);
  assert.match(app, /reportStartupStage\("settings-restored"\)/);
  assert.match(app, /reportStartupStage\("window-ready"\)/);
  assert.match(app, /reportStartupStage\("plugins-ready"\)/);
  assert.match(app, /reportStartupStage\("media-tools-checked"\)/);
  assert.match(app, /reportStartupStage\("startup-complete"\)/);
  // Title first: setTitle precedes the pluginEngine.initialize() call.
  assert.ok(
    app.indexOf("await appWindow.setTitle(WINDOW_TITLE)") <
      app.indexOf("pluginEngine\n          .initialize()"),
    "window title must be set before plugin init starts",
  );
  // Settings are parsed once: readLocalPersistedState appears only in its
  // definition and in one call site.
  assert.equal(app.match(/readLocalPersistedState\(\)/g)?.length, 2);
});

test("startup timing test file is wired into the npm test scripts", () => {
  const pkg = JSON.parse(fs.readFileSync("package.json", "utf8"));
  assert.match(pkg.scripts.test, /tests\/startupTiming\.test\.mjs/);
  assert.match(pkg.scripts["test:all"], /tests\/startupTiming\.test\.mjs/);
});
