import { createInterface } from "node:readline";

export async function serve(methods, dispose = async () => {}, notifications = [], { multiplex = false } = {}) {
  const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
  const active = new Map();
  const requests = new Set();
  const observers = new Set();
  const allowedNotifications = new Set(notifications);
  let maxInFlight = 1;
  let started = false;
  let roots = 0;
  let closed = false;
  let cleanup;
  const release = () => cleanup ??= Promise.allSettled(observers).then(dispose);
  const send = frame => {
    if (!closed) process.stdout.write(JSON.stringify({ v: 1, ...frame }) + "\n");
  };

  async function answer({ id, method, args, controlled }, parent) {
    const controller = new AbortController();
    const request = { controller, pending: undefined, finishing: false, depth: (parent?.depth ?? 0) + 1 };
    if (parent) parent.child = id;
    else roots++;
    active.set(id, request);
    let sequence = 0;
    const callHost = (method, args, signal) => {
      if (request.finishing || active.get(id) !== request) throw new Error("host request has ended");
      if (request.pending) throw new Error("only one callback may be outstanding");
      if (closed) throw new Error("host disconnected during callback");
      signal?.throwIfAborted();
      const callback = ++sequence;
      const cancel = () => send({ id, callback, control: "cancel_callback" });
      signal?.addEventListener("abort", cancel, { once: true });
      const pending = { callback, cancel: signal ? cancel : undefined };
      const reply = new Promise((resolve, reject) => {
        Object.assign(pending, { resolve, reject });
        request.pending = pending;
        send({ id, callback, method, args });
      }).finally(() => signal?.removeEventListener("abort", cancel));
      pending.settled = reply.then(() => {}, () => {});
      return reply;
    };
    const control = {
      signal: controller.signal,
      cancelHost: () => {
        if (!controlled) throw new Error("host has not granted cancellation");
        send({ id, control: "cancel" });
      },
    };
    let result;
    try {
      if (!Object.hasOwn(methods, method)) throw new Error("unsupported adapter method " + method);
      const value = await methods[method](args, callHost, control);
      result = { id, value: value ?? null };
    } catch (error) {
      result = { id, error: String(error.message ?? error) };
    }
    request.finishing = true;
    const pending = request.pending;
    if (pending) {
      pending.cancel?.();
      await pending.settled;
    }
    active.delete(id);
    if (parent) parent.child = undefined;
    else roots--;
    try {
      send(result);
    } catch (error) {
      send({ id, error: String(error.message ?? error) });
    }
  }

  await new Promise((resolve, reject) => {
    const fail = error => {
      reject(error);
      lines.close();
    };
    process.stdout.on("error", error => {
      if (error.code === "EPIPE") lines.close();
      else fail(error);
    });
    lines.on("line", line => {
      try {
        const frame = JSON.parse(line);
        const { id, method } = frame;
        if (frame.v === 1 && typeof frame.notification === "string" && id === undefined) {
          const name = frame.notification;
          if (!allowedNotifications.has(name) || !Object.hasOwn(methods, name)) {
            console.error("Unsupported adapter notification " + name);
          } else if (observers.size >= 128) {
            console.error("Adapter notification queue is full");
          } else if (!cleanup) {
            const observer = Promise.resolve().then(() => methods[name](frame.args));
            observers.add(observer);
            void observer.then(() => observers.delete(observer), error => {
              observers.delete(observer);
              console.error("Adapter notification failed: " + String(error?.message ?? error));
            });
          }
          return;
        }
        if (frame.v !== 1 || !Number.isSafeInteger(id) || id < 1) throw new Error("invalid request");
        if (frame.control === "abort") {
          // This can arrive while a nested request or a tool promise is active.
          active.get(id)?.controller.abort();
          return;
        }
        if (frame.callback !== undefined) {
          const request = active.get(id);
          const pending = request?.pending;
          if (!pending || request.child !== undefined || pending.callback !== frame.callback) throw new Error("unexpected callback reply");
          request.pending = undefined;
          if (typeof frame.error === "string") pending.reject(new Error(frame.error));
          else pending.resolve(frame.value);
          return;
        }
        if (typeof method !== "string" || active.has(id) || cleanup) throw new Error("invalid request identity");
        if (method === "@aios/channel") {
          const n = frame.args?.max_in_flight;
          if (started || !multiplex || !Number.isSafeInteger(n) || n < 2 || n > 4096) {
            send({ id, error: "unsupported worker channel" });
          } else {
            started = true;
            maxInFlight = n;
            send({ id, value: { multiplex: true, max_in_flight: n } });
          }
          return;
        }
        started = true;
        // Legacy connections have only one callback stack. On a multiplexed
        // connection an explicit parent identifies a suspended continuation.
        const parentId = maxInFlight === 1 ? [...active.keys()].at(-1) : frame.parent;
        const parent = active.get(parentId);
        if (parentId !== undefined) {
          if (!parent?.pending || parent.child !== undefined || parent.depth >= 16 || id <= parentId) {
            throw new Error("unexpected nested request");
          }
        } else if (roots >= maxInFlight) {
          throw new Error("worker channel capacity exceeded");
        }
        if (method === "shutdown") {
          if (active.size) throw new Error("cannot shut down during a request");
          release().then(
            () => send({ id, value: null }),
            error => send({ id, error: String(error.message ?? error) }),
          ).finally(() => lines.close());
        } else {
          const request = answer(frame, parent);
          requests.add(request);
          void request.then(() => requests.delete(request), fail);
        }
      } catch (error) {
        fail(error);
      }
    });
    lines.on("close", () => {
      closed = true;
      for (const { controller, pending } of active.values()) {
        controller.abort();
        pending?.reject(new Error("host disconnected during callback"));
      }
      void Promise.allSettled(requests).then(release).then(resolve, reject);
    });
    lines.on("error", fail);
  });
}
