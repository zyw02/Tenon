import { isDeepStrictEqual } from "node:util";
import { appendHistory } from "./dsh-transcript.mjs";

function comparableEvent({ time, ...event }) {
  if (event.type === "user/message") {
    const { id, ...data } = event.data;
    return { ...event, data };
  }
  if (event.type === "assistant/message" || event.type === "tool/result") {
    const { id, ...message } = event.data.message;
    return { ...event, data: { ...event.data, message } };
  }
  return event;
}

export function dshSessionArchive(persistence, { Session }, { SessionPersistenceNotFoundError }, llm) {
  return async ({ identity, history_bytes: length }, host, signal) => {
    if (!Number.isSafeInteger(length) || length <= 0) throw new Error("invalid archive history size");
    const chunks = [];
    for (let offset = 0; offset < length;) {
      const chunk = await host("archive.read", { offset }, signal);
      if (typeof chunk !== "string" || !chunk.length) throw new Error("missing archive history chunk");
      offset += Buffer.byteLength(chunk);
      if (offset > length) throw new Error("archive history exceeds the declared size");
      chunks.push(chunk);
    }
    const history = JSON.parse(chunks.join(""));
    const id = JSON.stringify([identity.agent, identity.session, identity.epoch]);
    const draft = Session.create(id);
    appendHistory(draft, { entries: [], turn: 0 }, history, llm);
    const expected = draft.snapshotEvents();
    let writer;
    try {
      writer = await persistence.open(id, "write", { signal });
    } catch (error) {
      if (!(error instanceof SessionPersistenceNotFoundError)) throw error;
      writer = await persistence.create(draft.header, { signal });
    }
    try {
      const { events } = await writer.read(undefined, undefined, { signal });
      const shared = Math.min(events.length, expected.length);
      for (let index = 0; index < shared; index++) {
        if (!isDeepStrictEqual(comparableEvent(events[index]), comparableEvent(expected[index]))) {
          throw new Error("DSH archive conflicts with committed Rust history at event " + index);
        }
      }
      if (events.length < expected.length) {
        await writer.append(expected.slice(events.length), { signal });
      }
      await writer.flush({ signal });
      return "durable";
    } finally {
      await writer.close();
    }
  };
}
