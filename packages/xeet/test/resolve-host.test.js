// The WHATWG host adapter stops reading a body at `maxBytes`. It used to buffer
// the whole response first and cut afterwards, so an oversized upstream body
// cost its full size in memory before the limit meant anything.
import { test } from "node:test";
import assert from "node:assert/strict";

import { existsSync } from "node:fs";
import { bindResolve, whatwgHost } from "../src/resolve.js";
import { DEFAULT_WASM_PATH, loadXeet } from "../src/node.js";

const CHUNK = 64 * 1024;

function streamingResponse(chunks, pulled, headers = {}) {
  let i = 0;
  const body = new ReadableStream({
    pull(controller) {
      if (i >= chunks) {
        controller.close();
        return;
      }
      pulled.count += 1;
      i += 1;
      controller.enqueue(new Uint8Array(CHUNK).fill(0x61));
    },
  });
  return new Response(body, { status: 200, headers: { "content-type": "text/html", ...headers } });
}

test("a declared length past the cap still delivers the first maxBytes", async () => {
  // The library reads a cut page's head for its card tags, so a body that
  // announces 4 MiB must still arrive as its first 100,000 bytes, truncated.
  const pulled = { count: 0 };
  const host = whatwgHost({
    fetch: async () => streamingResponse(64, pulled, { "content-length": String(64 * CHUNK) }),
  });
  const response = await host.fetch({ url: "https://example.test/page", maxBytes: 100_000 });
  assert.equal(response.truncated, true);
  assert.equal(response.body.byteLength, 100_000);
  assert.ok(pulled.count <= 3, `pulled ${pulled.count} chunks of 64`);
});

test("the host reads up to maxBytes and stops, not the whole body", async () => {
  const pulled = { count: 0 };
  const host = whatwgHost({ fetch: async () => streamingResponse(64, pulled) });
  const response = await host.fetch({ url: "https://example.test/page", maxBytes: 100_000 });
  assert.equal(response.truncated, true);
  assert.equal(response.body.byteLength, 100_000);
  // 100,000 bytes is one full 64 KiB chunk and part of a second; a whole-body
  // read would have pulled all 64 (4 MiB).
  assert.ok(pulled.count <= 3, `pulled ${pulled.count} chunks of 64`);
});

test("a body under maxBytes is read whole and not marked truncated", async () => {
  const pulled = { count: 0 };
  const host = whatwgHost({ fetch: async () => streamingResponse(2, pulled) });
  const response = await host.fetch({ url: "https://example.test/page", maxBytes: 1_000_000 });
  assert.equal(response.truncated, false);
  assert.equal(response.body.byteLength, 2 * CHUNK);
});

test("bindResolve forwards apiKey into the wasm options payload", async () => {
  let seenOptions = null;
  const fakeWasm = {
    async resolve(_input, optionsJson) {
      seenOptions = JSON.parse(optionsJson);
      return JSON.stringify({ post: { text: "ok" }, links: {}, media: {}, source: { pinned: false }, warnings: [] });
    },
    async resolve_links() {
      return JSON.stringify({});
    },
  };
  const { resolve } = bindResolve(fakeWasm);
  await resolve("https://x.com/jack/status/20", { media: false, apiKey: "  x-tok-123  " });
  assert.equal(seenOptions.apiKey, "x-tok-123");
  await resolve("plain text", { media: false });
  assert.equal("apiKey" in seenOptions, false);
});

test("wasm resolve uses official X API v2, requires apiKey, and sends auth only to api.x.com", { skip: !existsSync(DEFAULT_WASM_PATH) }, async () => {
  const xeet = await loadXeet({ lazy: true });
  const seen = [];
  const png = Buffer.from([
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
    0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, 0x60,
    0x08, 0x02, 0x00, 0x00, 0x00,
  ]);
  const host = whatwgHost({
    fetch: async (url, init) => {
      seen.push({ url, headers: init?.headers ?? {} });
      if (url.startsWith("https://api.x.com/2/tweets/20?")) {
        assert.equal(init?.headers?.authorization, "Bearer wasm-test-key");
        return new Response(
          JSON.stringify({
            data: {
              id: "20",
              text: "just setting up my twttr",
              created_at: "2006-03-21T20:50:14.000Z",
              author_id: "12",
              public_metrics: { reply_count: 1, retweet_count: 2, quote_count: 3, like_count: 4, impression_count: 5, bookmark_count: 6 },
            },
            includes: {
              users: [{
                id: "12",
                name: "jack",
                username: "jack",
                verified_type: "blue",
                profile_image_url: "https://pbs.twimg.com/profile_images/1/jack_normal.png",
              }],
            },
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url === "https://pbs.twimg.com/profile_images/1/jack_x96.png") {
        assert.equal(init?.headers?.authorization, undefined, "must not leak auth to pbs.twimg.com");
        assert.equal(init?.headers?.connection, undefined, "must not disable keep-alive");
        return new Response(png, { status: 200, headers: { "content-type": "image/png" } });
      }
      return new Response("not found", { status: 404 });
    },
    lookup: async () => ["93.184.216.34"],
  });

  await assert.rejects(
    () => xeet.resolve("https://x.com/jack/status/20", { media: false }, host),
    (err) => err.code === "missing_api_key" && err.status === 401,
  );
  assert.equal(seen.length, 0);

  const resolved = await xeet.resolve("https://x.com/jack/status/20", { apiKey: "wasm-test-key", media: true, dpr: 2 }, host);
  assert.equal(resolved.post.text, "just setting up my twttr");
  assert.equal(resolved.post.author.handle, "jack");
  assert.equal(resolved.post.counts.reposts, 5);
  assert.ok(resolved.post.author.avatar);
  assert.equal(seen.length, 2);
});
