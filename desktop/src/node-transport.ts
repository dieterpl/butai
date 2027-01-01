// The bridge's sockets, on Node. `node:net` opens a Unix socket and a Windows
// named pipe by the same call, so this is the same file on both.

import { request } from "node:http";
import { connect } from "node:net";
import { Readable } from "node:stream";

import type { Transport } from "../../web/server/transport.ts";

/** Replies that may not carry a body, which `Response` insists on. */
const EMPTY = new Set([204, 205, 304]);

export const nodeTransport: Transport = {
  request: (socketPath, path, { method, headers, body, signal }) =>
    new Promise((resolve, reject) => {
      const req = request(
        {
          socketPath,
          path,
          method,
          // One connection per request. A kept-alive one outlives a daemon that
          // restarts, and the next request would fail on it.
          agent: false,
          headers: { Host: "localhost", ...headers, ...(body ? { "Content-Length": body.byteLength } : {}) },
          ...(signal ? { signal } : {}),
        },
        (res) => {
          const status = res.statusCode ?? 502;
          const out = new Headers();
          for (const [name, value] of Object.entries(res.headers)) {
            if (value !== undefined) out.set(name, Array.isArray(value) ? value.join(", ") : value);
          }
          if (EMPTY.has(status)) {
            res.resume();
            resolve(new Response(null, { status, headers: out }));
          } else {
            resolve(new Response(Readable.toWeb(res) as unknown as BodyInit, { status, headers: out }));
          }
        },
      );
      req.on("error", reject);
      req.end(body);
    }),

  connect: (path, on) =>
    new Promise((resolve, reject) => {
      const socket = connect(path);
      socket.once("error", reject);
      socket.once("connect", () => {
        socket.off("error", reject);
        // `close` always follows, and is the one that is listened to.
        socket.on("error", () => {});
        socket.on("data", (chunk) => on.data(chunk as Buffer));
        socket.on("close", () => on.close());
        resolve(socket);
      });
    }),
};
