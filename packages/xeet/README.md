# `@xeet/core`

Render X (Twitter) posts to Retina PNG without a browser — X's own layout, fonts, emoji, fallback shaping, and line-breaking rules rebuilt in safe Rust and compiled to WebAssembly.

**[xeet-rs.vercel.app](https://xeet-rs.vercel.app)** · **[GitHub](https://github.com/rauchg/xeet)**

## Install

```sh
npm i @xeet/core
```

## Node.js / Bun / Deno

```ts
import { writeFileSync } from "node:fs";
import { loadXeet } from "@xeet/core/node";

const xeet = await loadXeet();

// Resolve a live x.com URL via the official X API v2 (follows link cards and downloads media in parallel)
const { post } = await xeet.resolve("https://x.com/jack/status/20", {
  apiKey: process.env.X_API_KEY,
  media: true,
});

// Render to PNG + structured layout report (synchronous, zero network I/O)
const { png, report } = xeet.render(post, {
  surface: "web-timeline", // "web-timeline" | "web-detail" | "ios-timeline" | "ios-detail"
  width: 390,
  theme: "dark",
  dpr: 2,
});

writeFileSync("post.png", png);
console.log(report.size);
```

## Browser / Edge WebAssembly

```ts
import { bind, createFontPacks } from "@xeet/core";
import init, * as wasm from "./wasm/xeet_wasm.js";

await init("./wasm/xeet_wasm_bg.wasm");
const packs = createFontPacks({
  manifest: await fetch("./wasm/fonts/packs.json").then((r) => r.json()),
  read: (name) => fetch(`./wasm/fonts/${name}`).then((r) => r.arrayBuffer()).then((b) => new Uint8Array(b)),
});
const post = {
  text: "Ship fast, render faster.",
  author: { name: "Vercel", handle: "vercel", verified: "business", squareAvatar: true },
};
await packs.ensureFonts(wasm, { post });
const xeet = bind(wasm);

const { png, report } = xeet.render(post, { surface: "ios-timeline", width: 382, theme: "dark", dpr: 3 });
```

## Exports

| Export | Description |
|---|---|
| `@xeet/core` | `bind(wasm)`, `createFontPacks(...)`, `whatwgHost(...)`, `XeetError`, `LIMITS`, `POST_SCHEMA` |
| `@xeet/core/node` | `loadXeet()`, `loadXeetSync()` — loads the bundled WASM core and lazy font packs in Node.js |
| `@xeet/core/resolve` | `whatwgHost({ fetch, lookup, cache })` — network adapter injected into `xeet.resolve()` and `xeet.resolveLinks()` |
| `@xeet/core/schemas` | JSON Schemas (`POST_SCHEMA`, `RENDER_OPTIONS_SCHEMA`) |
| `@xeet/core/limits` | Validation limits (`LIMITS`, e.g. `media: 20`, `width: [100, 1200]`, `dpr: [1, 4]`) |
| `@xeet/core/mcp` | Model Context Protocol tool definitions (`TOOLS`) |

### Instance methods & return values ([`Xeet`](./src/types.d.ts#L280) · [`abi.js`](./src/abi.js#L80))

- `render(post, options?)` → [`RenderResult`](./src/types.d.ts#L160) (`{ png: Uint8Array, report: Report }`, PNG pixel size `ceil(report.size.width * dpr)` × `ceil(report.size.height * dpr)`)
- `renderPng(post, options?)` → `Uint8Array`
- `renderRgba(post, options?)` → [`RgbaResult`](./src/types.d.ts#L168) (`{ width: number, height: number, rgba: Uint8Array, report: Report }`)
- `renderMany(post, optionsList)` → [`BatchItem[]`](./src/types.d.ts#L180) (`Array<{ png: Uint8Array, report: Report, paint: number }>`)
- `explain(post, options?)` → [`Report`](./src/types.d.ts#L134) (`{ ruleset, verifiedFor, size: { width, height }, length, text, entities, hidden, attachment, warnings }`)
- `hasShowMore(post, options?)` → `boolean` (pass `{ expanded: true }` to `render()` to expand `"Show more"`)
- `sheet({ post, widths?, themes?, dpr? })` → `Uint8Array`
- `resolve(input, options?, host?)` → `Promise<`[`Resolved`](./src/types.d.ts#L267)`>` (`{ post, links, media, source, warnings }`)
- `resolveLinks(url, options?, host?)` → `Promise<`[`ResolvedLink`](./src/types.d.ts#L238)`>` (`{ meta, chain, finalUrl, tags, imageUrl, image?, notes, cached }`)
- Errors throw [`XeetError`](./src/types.d.ts#L316) (`{ code, status, fields, notes }`) or [`ResolveError`](./src/types.d.ts#L327) (`{ code, status, fields }`)

## License

Apache-2.0 — see [`LICENSE`](../../LICENSE).
