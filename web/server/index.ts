// The butai web bridge — from butai Unix sockets to a browser.
//
// A browser cannot open an AF_UNIX socket, so this server (typically a container
// with the butai socket bind-mounted in, the same pattern as mounting
// /var/run/docker.sock) does four jobs:
//
//   * serves the client at `/`
//   * relays the daemon's **framed streaming protocol** over a WebSocket at
//     `/ws` — the client draws its chrome from the REST API and streams only ONE
//     pane, the centre "stage", over this socket
//   * proxies `/api/*` to the daemon's HTTP-over-socket API (`/v1/*`), and
//     aggregates a whole-world snapshot at `/api/state`
//   * relays the daemon's push channel, `GET /v1/events`, to the browser as
//     Server-Sent Events at `/api/events`
//
// The daemon itself is never modified: it speaks only over its AF_UNIX socket
// (framed + HTTP on the same socket, routed by a first-byte sniff). This bridge
// is a pure translator, which keeps the daemon's one-socket contract intact —
// forward the socket over SSH and the browser client works against a remote host
// unchanged.
//
// **Several daemons, one browser.** The TUI's tab bar spans machines, and so
// does this: the bridge holds a *list* of sockets. Every read that is "the whole
// world" is the union across them, a daemon that is down is a marker rather than
// an exception, and every id that crosses to the browser is qualified with the
// daemon it came from — see `routing.ts` for the whole of that rule. The
// single-daemon case needs no configuration.
//
// **No dependencies.** Bun's `fetch` speaks to a Unix socket and `Bun.serve`
// speaks WebSocket, which between them are the two things that made the Python
// version 1,503 lines. A bridge is not a place that needs a framework.

import { handle, ROSTER } from "./handle.ts";
import { json } from "./reply.ts";
import { builtClientPresent } from "./static.ts";
import { websocket, type WsData } from "./ws.ts";

const port = Number(Bun.env.PORT ?? "8080");
const server = Bun.serve<WsData>({
  port,
  idleTimeout: 0, // an event stream and a pane socket are both meant to sit quiet
  fetch: (req, server) => handle(req, (daemon) => server.upgrade(req, { data: { daemon } })),
  websocket,
  error(e) {
    return json(500, { error: e.message });
  },
});

const where = ROSTER.view()
  .daemons.map((d) => `${d.key}=${d.socket}`)
  .join(", ");
console.log(
  `butai web bridge on :${server.port}, bridging ${where}` + (builtClientPresent() ? "" : " (no built client — run `bun run build`)"),
);
