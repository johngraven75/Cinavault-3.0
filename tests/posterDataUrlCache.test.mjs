import test from "node:test";
import assert from "node:assert/strict";

import {
  clearPosterDataUrlCache,
  getCachedPosterDataUrl,
  getPosterDataUrl,
  prefetchPosterDataUrls,
} from "../src/utils/posterDataUrlCache.ts";

const calls = [];
let batchCalls = 0;

async function fakeInvoke(command, args) {
  calls.push({ command, args });
  if (command === "get_poster_data_url") {
    return `data:image/jpeg;base64,${Buffer.from(args.path).toString("base64")}`;
  }
  if (command === "get_poster_data_urls") {
    batchCalls += 1;
    return Object.fromEntries(
      args.paths.map((path) => [
        path,
        `data:image/jpeg;base64,${Buffer.from(path).toString("base64")}`,
      ]),
    );
  }
  throw new Error(`unexpected command ${command}`);
}

function singleCalls() {
  return calls.filter((call) => call.command === "get_poster_data_url").length;
}

test("poster cache resolves each distinct path with one IPC call", async () => {
  clearPosterDataUrlCache();
  calls.length = 0;
  const first = await getPosterDataUrl("/media/A.jpg", fakeInvoke);
  const second = await getPosterDataUrl("/media/A.jpg", fakeInvoke);
  assert.equal(first, second);
  assert.equal(singleCalls(), 1);
  assert.equal(
    getCachedPosterDataUrl("/media/A.jpg"),
    `data:image/jpeg;base64,${Buffer.from("/media/A.jpg").toString("base64")}`,
  );
});

test("poster cache shares one in-flight fetch between concurrent mounts", async () => {
  clearPosterDataUrlCache();
  calls.length = 0;
  const [a, b] = await Promise.all([
    getPosterDataUrl("/media/B.jpg", fakeInvoke),
    getPosterDataUrl("/media/B.jpg", fakeInvoke),
  ]);
  assert.equal(a, b);
  assert.equal(singleCalls(), 1);
});

test("poster prefetch resolves a visible window in one batched call", async () => {
  clearPosterDataUrlCache();
  calls.length = 0;
  batchCalls = 0;
  await prefetchPosterDataUrls(
    ["/media/C.jpg", "/media/D.jpg", "/media/C.jpg"],
    fakeInvoke,
  );
  assert.equal(batchCalls, 1);
  assert.equal(singleCalls(), 0);
  assert.ok(getCachedPosterDataUrl("/media/C.jpg"));
  assert.ok(getCachedPosterDataUrl("/media/D.jpg"));
  // A prefetched poster does not trigger another IPC call on render.
  await getPosterDataUrl("/media/C.jpg", fakeInvoke);
  assert.equal(singleCalls(), 0);
});

test("clearing the poster cache forces a fresh fetch", async () => {
  clearPosterDataUrlCache();
  calls.length = 0;
  await getPosterDataUrl("/media/E.jpg", fakeInvoke);
  clearPosterDataUrlCache();
  await getPosterDataUrl("/media/E.jpg", fakeInvoke);
  assert.equal(singleCalls(), 2);
});
