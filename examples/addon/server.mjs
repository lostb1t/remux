// An example addon for Remux, to test with and to start your own from.
// It shows what docs/addon-spec.md describes. Run it with: node server.mjs

import { randomBytes } from "node:crypto";
import { createServer } from "node:http";

const PORT = Number(process.env.PORT ?? 7000);
// Where the addon can reach Remux.
const REMUX_URL = process.env.REMUX_URL ?? "http://localhost:3000";
// Part of the addon's address, so that only Remux can call it. Set your own to
// keep the same address when the addon starts again.
const SECRET = process.env.SECRET ?? randomBytes(24).toString("hex");

const manifest = {
  id: "org.remux.example",
  name: "Remux example",
  version: "1.0.0",
  description: "Tests what Remux supports",
  resources: ["stream", "player", "library"],
  types: ["movie", "series"],
  idPrefixes: ["tt"],
  catalogs: [],
  remux: { api: true },
};

// What Remux told us, newest first.
const events = [];

// Streams, the Stremio way: one free film, Big Buck Bunny.
function streams(type, id) {
  if (type !== "movie" || id !== "tt1254207") return [];
  return [
    {
      name: "Example",
      description: "Big Buck Bunny 720p",
      url: "https://archive.org/download/BigBuckBunny_124/Content/big_buck_bunny_720p_surround.mp4",
    },
  ];
}

// The addon's own endpoints: /remux/addons/org.remux.example/{path} on Remux.
const endpoints = {
  // For everyone, signed in or not.
  "GET /hello": () => json({ hello: "world" }),

  // Everything Remux sent, to see how it arrives. Hides the sign-in, because
  // that works like a password.
  "GET /echo": echo,
  "POST /echo": echo,

  // Only for signed-in users. Remux leaves this check to the addon.
  "GET /whoami": async ({ query, headers }) => {
    if (!query.has("userId")) return json({ error: "sign in first" }, 403);
    // The sign-in works on Remux as it is. X-Forwarded-For keeps the user's
    // own IP on their device.
    const answer = await fetch(`${REMUX_URL}/users/me`, {
      headers: {
        Authorization: headers.authorization,
        "X-Forwarded-For": headers["x-forwarded-for"] ?? "",
      },
    });
    if (!answer.ok) return json({ error: `Remux answered ${answer.status}` }, 502);
    const user = await answer.json();
    return json({ userId: query.get("userId"), signedInAs: user.Name });
  },

  // What Remux told us about what users watch.
  "GET /events": ({ query }) =>
    query.has("userId") ? json(events) : json({ error: "sign in first" }, 403),

  // A page, and a redirect to it.
  "GET /page": () => ({
    status: 200,
    headers: { "Content-Type": "text/html; charset=utf-8" },
    body: "<!doctype html><title>Example</title><h1>A page of the example addon</h1>",
  }),
  "GET /go": () => ({ status: 302, headers: { Location: "page" }, body: "" }),
};

function echo({ method, path, query, headers, body }) {
  const { authorization, cookie, ...rest } = headers;
  return json({
    method,
    path,
    query: Object.fromEntries(query),
    signedIn: Boolean(authorization),
    headers: rest,
    body,
  });
}

function json(value, status = 200) {
  return {
    status,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(value, null, 2),
  };
}

async function answer(request) {
  const url = new URL(request.url, "http://addon");
  if (!url.pathname.startsWith(`/${SECRET}/`)) return json({ error: "not found" }, 404);
  const path = url.pathname.slice(SECRET.length + 1);

  if (path === "/manifest.json") return json(manifest);

  if (path === "/api" || path.startsWith("/api/")) {
    const own = path.slice("/api".length) || "/";
    const endpoint = endpoints[`${request.method} ${own}`];
    if (!endpoint) return json({ error: "no such endpoint" }, 404);
    let body = "";
    for await (const chunk of request) body += chunk;
    return endpoint({
      method: request.method,
      path: own,
      query: url.searchParams,
      headers: request.headers,
      body,
    });
  }

  // Stremio: /{resource}/{type}/{id}/{extra}.json, where extra is optional.
  const [resource, type, id, extra = ""] = path
    .slice(1)
    .replace(/\.json$/, "")
    .split("/")
    .map(decodeURIComponent);
  if (resource === "stream") return json({ streams: streams(type, id) });
  if (resource === "player" || resource === "library") {
    const event = {
      at: new Date().toISOString(),
      resource,
      type,
      id,
      ...Object.fromEntries(new URLSearchParams(extra)),
    };
    events.unshift(event);
    events.length = Math.min(events.length, 100);
    console.log(event);
    return json({ success: true });
  }
  return json({ error: "not found" }, 404);
}

createServer(async (request, response) => {
  let result;
  try {
    result = await answer(request);
  } catch (error) {
    console.error(error);
    result = json({ error: "something went wrong" }, 500);
  }
  response.writeHead(result.status, result.headers);
  response.end(result.body);
}).listen(PORT, () => {
  console.log("Add this address in Remux, under Addons:\n");
  console.log(`  http://localhost:${PORT}/${SECRET}/manifest.json\n`);
});
