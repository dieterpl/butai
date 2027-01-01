// The app's own server, on Node as it ships, in front of a real daemon.
// `BUTAI_BIN` names the binary, as it does for `web/test/ws.test.ts`.

import assert from "node:assert/strict";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { request, type IncomingHttpHeaders } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { WebSocket } from "ws";

import { useTransport } from "../../web/server/transport.ts";
import { nodeTransport } from "../src/node-transport.ts";
import { COOKIE, serve, type Served } from "../src/serve.ts";

// Not an import: bun bundles `node:test` as `test`, which is this directory.
const { after, before, test } = process.getBuiltinModule("node:test");

const bin = process.env.BUTAI_BIN;
const skip = bin ? false : "set BUTAI_BIN to a butai binary";
let home: string;
let daemon: ChildProcess;
let served: Served;

before(async () => {
  if (!bin) return;
  for (const key of Object.keys(process.env)) if (key.startsWith("BUTAI") && key !== "BUTAI_BIN") delete process.env[key];
  home = mkdtempSync(join(tmpdir(), "btd"));
  const env = { ...process.env, BUTAI_HOME: home };
  daemon = spawn(bin, ["daemon"], { env, stdio: "ignore" });
  execFileSync(bin, ["ls"], { env });
  const { endpoint } = JSON.parse(execFileSync(bin, ["--json", "whoami"], { env, encoding: "utf8" }));
  process.env.BUTAI_SOCKET = endpoint;
  useTransport(nodeTransport);
  const { handle } = await import("../../web/server/handle.ts");
  served = await serve(handle, 0);
});

after(async () => {
  served?.close();
  if (daemon) {
    const gone = new Promise((resolve) => daemon.once("exit", resolve));
    daemon.kill();
    await gone; // it writes its session on the way out
  }
  if (home) rmSync(home, { recursive: true, force: true });
});

const cookie = () => `${COOKIE}=${served.secret}`;

/** Not `fetch`, which will not send a `Host` or an `Origin` it did not choose. */
function get(path: string, headers: Record<string, string>): Promise<{ status: number; headers: IncomingHttpHeaders; body: string }> {
  return new Promise((resolve, reject) => {
    const req = request(new URL(path, served.url), { headers, agent: false }, (res) => {
      let body = "";
      res.setEncoding("utf8");
      const done = () => resolve({ status: res.statusCode!, headers: res.headers, body });
      res.on("data", (chunk: string) => {
        body += chunk;
        // An event stream never ends by itself; the first record is enough.
        if (res.headers["content-type"]?.includes("event-stream") && body.includes("event: snapshot")) {
          done();
          req.destroy();
        }
      });
      res.on("end", done);
    });
    req.on("error", reject);
    req.end();
  });
}

test("only the window gets in", { skip }, async () => {
  const host = new URL(served.url).host;
  assert.equal((await get("/api/state", {})).status, 403, "no cookie");
  assert.equal((await get("/api/state", { cookie: `${COOKIE}=${"0".repeat(64)}` })).status, 403, "wrong cookie");
  assert.equal((await get("/api/state", { cookie: cookie(), host: "evil.example" })).status, 403, "another name for it");
  assert.equal((await get("/api/state", { cookie: cookie(), origin: "http://evil.example" })).status, 403, "another page");
  assert.equal((await get("/api/state", { cookie: cookie(), origin: `http://${host}` })).status, 200);
});

test("requests and the event stream reach the daemon", { skip }, async () => {
  const state = await get("/api/state", { cookie: cookie() });
  assert.ok(Array.isArray(JSON.parse(state.body).workspaces));
  const events = await get("/api/events", { cookie: cookie() });
  assert.match(events.body, /event: hello/);
});

test("the pane socket carries frames both ways, and not for strangers", { skip }, async () => {
  const url = served.url.replace("http", "ws") + "ws";
  const open = (headers: Record<string, string>) =>
    new Promise<string>((resolve) => {
      const ws = new WebSocket(url, { headers });
      ws.on("unexpected-response", (_req, res) => resolve(`refused ${res.statusCode}`));
      ws.on("error", () => resolve("refused"));
      ws.on("open", () =>
        ws.send(JSON.stringify({ hello: { proto_version: 1, encoding: "json", cols: 80, rows: 24, target: "default", cwd: home } })),
      );
      ws.on("message", (data) => {
        resolve(data.toString());
        ws.close();
      });
    });
  assert.match(await open({}), /^refused/);
  assert.match(await open({ cookie: cookie(), origin: "http://evil.example" }), /^refused/);
  assert.match(await open({ cookie: cookie() }), /hello|error/);
});
