// The bridge behind a Node server, for this app's window and nothing else.
//
// A port on 127.0.0.1 is open to every program on the machine and to any web
// page that can guess it, and behind this one is a shell. So a request must
// carry a secret only the window was given (as a cookie, which the browser also
// puts on the WebSocket and the event stream), and it must name this server
// itself, which a page that had its own host name pointed here cannot.

import { randomBytes, timingSafeEqual } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { Readable } from "node:stream";
import { WebSocketServer } from "ws";

import type { DaemonRef } from "../../web/server/roster.ts";
import { Bridge } from "../../web/server/ws.ts";

export const COOKIE = "butai-window";

export interface Served {
  url: string;
  secret: string;
  close(): void;
}

type Handle = (req: Request, upgrade: (daemon: DaemonRef) => boolean) => Promise<Response>;

export async function serve(handle: Handle, preferredPort: number): Promise<Served> {
  const secret = randomBytes(32).toString("hex");
  let host = "";

  const allowed = (req: IncomingMessage): boolean => {
    const cookie = /(?:^|;\s*)butai-window=([0-9a-f]+)/.exec(req.headers.cookie ?? "")?.[1] ?? "";
    const origin = req.headers.origin;
    return (
      req.headers.host === host &&
      (origin === undefined || origin === `http://${host}`) &&
      cookie.length === secret.length &&
      timingSafeEqual(Buffer.from(cookie), Buffer.from(secret))
    );
  };

  const server = createServer((req, res) => {
    if (!allowed(req)) {
      res.writeHead(403).end();
      return;
    }
    answer(handle, req, res).catch(() => res.destroy());
  });

  const sockets = new WebSocketServer({ noServer: true });
  server.on("upgrade", (req, socket, head) => {
    if (!allowed(req)) {
      socket.end("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
      return;
    }
    let upgraded = false;
    void handle(new Request(`http://${host}${req.url}`), (daemon) => {
      upgraded = true;
      sockets.handleUpgrade(req, socket, head, (ws) => {
        const bridge = new Bridge(ws);
        ws.on("message", (data, binary) => {
          const bytes = data as Buffer;
          bridge.fromBrowser(binary ? bytes : bytes.toString());
        });
        ws.on("close", () => bridge.close());
        ws.on("error", () => bridge.close());
        void bridge.dial(daemon);
      });
      return true;
    })
      .catch(() => undefined)
      .then(() => upgraded || socket.destroy());
  });

  // The same port each time when it is free: what the page remembers (its theme,
  // its layout) is kept per address, port included.
  await listen(server, preferredPort).catch(() => listen(server, 0));
  host = `127.0.0.1:${(server.address() as AddressInfo).port}`;
  return { url: `http://${host}/`, secret, close: () => server.close() };
}

function listen(server: ReturnType<typeof createServer>, port: number): Promise<void> {
  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
}

async function answer(handle: Handle, req: IncomingMessage, res: ServerResponse): Promise<void> {
  const method = req.method ?? "GET";
  const headers = new Headers();
  for (const [name, value] of Object.entries(req.headers)) {
    if (typeof value === "string") headers.set(name, value);
  }
  let body: Uint8Array | undefined;
  if (method !== "GET" && method !== "HEAD") {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk as Buffer);
    body = Buffer.concat(chunks);
  }
  const reply = await handle(
    new Request(`http://${req.headers.host}${req.url}`, {
      method,
      headers,
      ...(body?.byteLength ? { body: body as BodyInit } : {}),
    }),
    () => false,
  );
  res.writeHead(reply.status, Object.fromEntries(reply.headers));
  if (!reply.body) {
    res.end();
    return;
  }
  const stream = Readable.fromWeb(reply.body as unknown as Parameters<typeof Readable.fromWeb>[0]);
  // An event stream only ends when the page leaves, and this is how the daemon
  // hears of it.
  res.on("close", () => stream.destroy());
  stream.on("error", () => res.destroy());
  stream.pipe(res);
}
