import { mkdir, realpath } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { digest, openClawSessionIdentity } from "./openclaw-identity.mjs";

function messageKey(index, message) {
  return `aios:v1:${index}:${digest(message)}`;
}

function matches(entry, index, message, nativeMessage) {
  const { timestamp, idempotencyKey, ...stored } = entry.message;
  const { timestamp: _timestamp, ...expected } = nativeMessage;
  return idempotencyKey === messageKey(index, message) && isDeepStrictEqual(stored, expected);
}

export async function openClawTranscript(root, directory) {
  await mkdir(directory, { recursive: true });
  const storePath = join(await realpath(directory), "sessions.json");
  const load = file => import(pathToFileURL(join(root, "dist", "plugin-sdk", file)));
  const { getSessionEntryAsync, upsertSessionEntry } = await load("session-store-runtime.js");
  const { appendSessionTranscriptMessagesByIdentity, readSessionTranscriptVisibleMessageDelta } =
    await load("session-transcript-runtime.js");

  const targetFor = identity => ({ ...openClawSessionIdentity(identity), storePath });

  async function session(identity) {
    const target = targetFor(identity);
    const entry = await getSessionEntryAsync(target);
    if (!entry) {
      await upsertSessionEntry({ ...target, entry: { sessionId: target.sessionId, updatedAt: Date.now() } });
    } else if (entry.sessionId !== target.sessionId) {
      throw new Error("OpenClaw transcript session identity changed");
    }
    return target;
  }

  async function read(target, limit) {
    const entries = [];
    let cursor;
    for (;;) {
      const page = await readSessionTranscriptVisibleMessageDelta({ ...target, cursor, maxMessages: 128 });
      if (page.kind === "missing" && !cursor) return entries;
      if (page.kind !== "page") throw new Error("OpenClaw transcript read failed: " + page.kind);
      entries.push(...page.entries);
      if (entries.length > limit) throw new Error("OpenClaw transcript advanced beyond the Rust ledger");
      if (!page.hasMore) return entries;
      if (page.cursor === cursor || !page.entries.length) throw new Error("OpenClaw transcript page did not advance");
      cursor = page.cursor;
    }
  }

  async function append(target, cursor, messages, nativeMessages) {
    const now = Date.now();
    const result = await appendSessionTranscriptMessagesByIdentity({
      ...target,
      messages: nativeMessages.map((message, offset) => ({
        message: { ...message, timestamp: now, idempotencyKey: messageKey(cursor + offset, messages[offset]) },
        now,
      })),
    });
    if (result.length !== messages.length || result.some(({ anchor }, offset) =>
      anchor?.activeMessagePosition !== cursor + offset
      || !matches(result[offset], cursor + offset, messages[offset], nativeMessages[offset]))) {
      throw new Error("OpenClaw transcript append returned an unexpected range");
    }
    return result;
  }

  async function acceptedRange(identity, cursor, messages, nativeMessages) {
    const target = await session(identity);
    const length = cursor + messages.length;
    const existing = await read(target, length);
    if (existing.length !== cursor && existing.length !== length) {
      throw new Error("OpenClaw transcript does not contain the accepted turn prefix");
    }
    if (existing.slice(cursor).some((entry, index) =>
      !matches(entry, cursor + index, messages[index], nativeMessages[index]))) {
      throw new Error("OpenClaw transcript differs from the accepted turn");
    }
    return { target, appended: existing.length === length };
  }

  return {
    consumer: key => "openclaw.context.v1:" + digest([storePath, key]),
    controlTarget(identity) {
      const target = targetFor(identity);
      return {
        agentId: target.agentId, sessionId: target.sessionId, sessionKey: target.sessionKey,
        sessionTarget: { ...target, targetKind: "runtime-session" },
      };
    },
    async sync(identity, messages, nativeMessages) {
      const target = await session(identity);
      const existing = await read(target, messages.length);
      if (existing.some((entry, index) => !matches(entry, index, messages[index], nativeMessages[index]))) {
        throw new Error("OpenClaw transcript differs from the Rust ledger");
      }
      const cursor = existing.length;
      const added = await append(target, cursor, messages.slice(cursor), nativeMessages.slice(cursor));
      return { target, messages: [...existing.map(entry => entry.message), ...added.map(entry => entry.message)] };
    },
    async committedTarget(identity, cursor, messages, nativeMessages) {
      const { target, appended } = await acceptedRange(identity, cursor, messages, nativeMessages);
      if (!appended) throw new Error("OpenClaw transcript is missing the accepted turn");
      return target;
    },
    async commit(identity, cursor, messages, nativeMessages) {
      const { target } = await acceptedRange(identity, cursor, messages, nativeMessages);
      // An already appended batch returns the original anchors on retry.
      const written = await append(target, cursor, messages, nativeMessages);
      const { anchor } = written[0];
      const advancementKey = "aios:" + digest([target.sessionId, identity.turn]);
      return {
        advancementKey,
        admission: { ...anchor, role: "user", logicalTurnId: advancementKey },
        terminal: written.at(-1).anchor,
        messages: written.map(entry => entry.message),
        sessionTarget: { ...target, storePath: anchor.storePath },
      };
    },
  };
}
