// How the bridge opens a daemon's socket.
//
// Bun does this natively and that is the default. The desktop app runs on Node,
// inside Electron, where `fetch` has no `unix` option and where on Windows the
// socket is a named pipe; it brings its own through `useTransport`.

export interface Connection {
  write(data: Uint8Array): unknown;
  end(): unknown;
}

export interface Transport {
  request(
    socket: string,
    path: string,
    init: { method: string; headers?: Record<string, string>; body?: Uint8Array; signal?: AbortSignal },
  ): Promise<Response>;
  connect(socket: string, on: { data(chunk: Uint8Array): void; close(): void }): Promise<Connection>;
}

const bun: Transport = {
  // The host in the URL is never resolved — `unix` decides where the connection
  // goes — but it has to be *there*, because the daemon reads the `Host` header.
  request: (socket, path, { body, ...init }) =>
    fetch(`http://localhost${path}`, { ...init, ...(body ? { body: body as BodyInit } : {}), unix: socket }),
  connect: (socket, on) =>
    Bun.connect({
      unix: socket,
      socket: { data: (_s, chunk) => on.data(chunk), close: () => on.close(), error: () => on.close() },
    }),
};

let current = bun;

export const transport = (): Transport => current;

export function useTransport(t: Transport): void {
  current = t;
}
