import net from "node:net";
import { workerData } from "node:worker_threads";
import { LineParser, MAX_BUFFERED_BYTES, frameLine } from "./protocol.mjs";

const { socketPath, signal, port, hello } = workerData;
const wakeSignal = new Int32Array(signal);
let failed = false;
let ready = false;

function wake(message) {
  port.postMessage(message);
  Atomics.add(wakeSignal, 0, 1);
  Atomics.notify(wakeSignal, 0);
}

function fail(error) {
  if (failed) return;
  failed = true;
  wake({ type: "error", error: String(error?.message ?? error) });
  socket.destroy();
}

const parser = new LineParser(
  frame => wake({ type: "frame", frame }),
  fail,
);
const socket = net.createConnection(socketPath);

socket.on("connect", () => {
  try {
    socket.write(frameLine(hello), "utf8", () => {
      if (failed) return;
      ready = true;
      wake({ type: "ready" });
    });
  } catch (error) {
    fail(error);
  }
});
socket.on("data", chunk => parser.push(chunk));
socket.on("error", fail);
socket.on("close", () => wake({ type: "close" }));

port.on("message", message => {
  if (failed || !ready || message?.type !== "write") return;
  try {
    const line = frameLine(message.frame);
    if (socket.writableLength + Buffer.byteLength(line) > MAX_BUFFERED_BYTES) {
      throw new Error("Sync connection write buffer is full");
    }
    socket.write(line, "utf8");
  } catch (error) {
    fail(error);
  }
});
port.on("close", () => socket.destroy());
port.start();
