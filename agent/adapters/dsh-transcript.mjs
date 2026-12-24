import { isDeepStrictEqual } from "node:util";
import { DatabaseSync } from "node:sqlite";

const text = text => [{ type: "text", text }];
const append = { surfaceOp: "append" };

export function nativeModelConfig({ provider, model }) {
  return { provider: "aios", model: JSON.stringify([provider, model]) };
}

export function appendHistory(session, state, messages, llm) {
  const batch = [];
  const entries = [];
  const first = session.seq;
  const record = (type, data, options) => {
    batch.push([type, data, options]);
    return first + batch.length - 1;
  };
  if (messages[0]?.kind !== "user" || messages.at(-1)?.kind !== "assistant") {
    throw new Error("expected complete accepted turns in the Rust transcript");
  }
  let turn = state.turn;
  let step = 0;
  const calls = new Map();
  for (const [index, item] of messages.entries()) {
    const { kind, value } = item;
    let event;
    switch (kind) {
      case "user":
        if (step !== 0) throw new Error("nested turn in the Rust transcript");
        record("turn/start", { turn: ++turn });
        event = record("user/message", llm.createUserMessage({
          content: text(value), source: { kind: "user" },
        }), append);
        record("step/start", { turn, step: ++step });
        break;
      case "steering":
        if (step === 0) throw new Error("steering without an open turn");
        event = record("user/message", llm.createUserMessage({
          content: text(value.map(part => part.text).join("\n")), source: { kind: "aios-steering" },
        }), append);
        break;
      case "assistant":
      case "calls": {
        if (step === 0 || calls.size) throw new Error("assistant response without a settled step");
        const content = kind === "assistant" ? text(value) : value.map(call => ({
          type: "tool-call", id: `aios:${turn}:${call.id}`, name: call.name, arguments: JSON.stringify(call.arguments),
        }));
        event = record("assistant/message", { turn, step, stream: [],
          message: llm.createAssistantMessage({ content, source: { provider: "aios", model: "bound" } }),
        }, append);
        if (kind === "assistant") {
          record("step/end", { turn, step });
          if (index + 1 === messages.length || messages[index + 1].kind === "user") {
            record("turn/end", { turn, reason: { kind: "completed" } });
            step = 0;
          } else {
            record("step/start", { turn, step: ++step });
          }
        } else {
          for (const [index, call] of content.entries()) {
            const id = value[index].id;
            if (calls.has(id)) throw new Error("duplicate tool call in the Rust transcript");
            const source = record("tool/call", { turn, step, callId: call.id,
              name: call.name, arguments: call.arguments });
            calls.set(id, { seq: source, id: call.id });
          }
        }
        break;
      }
      case "tool_result": {
        const source = calls.get(value.id);
        if (source === undefined) throw new Error("tool result without a matching call");
        event = record("tool/result", { turn, step,
          message: llm.createToolResultMessage({ callId: source.id,
            content: text(typeof value.outcome.data === "string" ? value.outcome.data : JSON.stringify(value.outcome.data)),
            isError: value.outcome.failed }),
        }, { ...append, sourceEventSeqs: [source.seq] });
        calls.delete(value.id);
        if (calls.size === 0) {
          record("step/end", { turn, step });
          record("step/start", { turn, step: ++step });
        }
        break;
      }
      default:
        throw new Error("unsupported Rust transcript message: " + kind);
    }
    entries.push({ seq: event, message: item });
  }
  if (step !== 0) throw new Error("unclosed turn in the Rust transcript");
  session.append(batch);
  for (const entry of entries) state.entries.push(entry);
  state.turn = turn;
}

export function openDshTranscript(file, sessions, llm) {
  const db = new DatabaseSync(file);
  db.exec(`PRAGMA synchronous = FULL;
    CREATE TABLE IF NOT EXISTS dsh_transcript (
      id TEXT PRIMARY KEY, revision INTEGER NOT NULL, snapshot TEXT NOT NULL
    ) STRICT`);
  const read = db.prepare("SELECT revision, snapshot FROM dsh_transcript WHERE id = ?");
  const insert = db.prepare("INSERT INTO dsh_transcript VALUES (?, 1, ?) ON CONFLICT DO NOTHING");
  const update = db.prepare("UPDATE dsh_transcript SET revision = revision + 1, snapshot = ? WHERE id = ? AND revision = ?");

  function open(identity) {
    const id = JSON.stringify([identity.agent, identity.session, identity.epoch]);
    const row = read.get(id);
    const state = row ? JSON.parse(row.snapshot) : { entries: [], turn: 0 };
    const session = sessions.prepare(id, { seed: state.events });
    const detach = sessions.enter(session);
    try {
      sessions.announce(session);
    } catch (error) {
      detach();
      throw error;
    }
    let revision = row?.revision;
    const view = {
      session,
      detach,
      sync(committed) {
        const prefix = state.entries.map(entry => entry.message);
        if (!isDeepStrictEqual(prefix, committed.slice(0, prefix.length))) {
          throw new Error("DSH transcript diverged from committed Rust history");
        }
        if (prefix.length === committed.length) return;
        appendHistory(session, state, committed.slice(prefix.length), llm);
        this.save();
      },
      commit(cursor, messages) {
        if (!Number.isSafeInteger(cursor) || cursor < 0 || cursor > state.entries.length) {
          throw new Error("invalid DSH transcript commit cursor");
        }
        if (cursor < state.entries.length) {
          const existing = state.entries.slice(cursor, cursor + messages.length).map(entry => entry.message);
          if (!isDeepStrictEqual(existing, messages)) throw new Error("conflicting DSH transcript commit");
          return "duplicate";
        }
        appendHistory(session, state, messages, llm);
        this.save();
        return "committed";
      },
      save() {
        const snapshot = JSON.stringify({ ...state, events: session.snapshotEvents() });
        const result = revision === undefined ? insert.run(id, snapshot) : update.run(snapshot, id, revision);
        if (result.changes !== 1) throw new Error("DSH transcript changed during the operation");
        revision = (revision ?? 0) + 1;
      },
      recordRecovery(recovery) {
        const start = session.snapshotEvents(session.seq - 1, session.seq)[0];
        if (start?.type !== "compaction/start" || start.data.turn !== null) {
          throw new Error("DSH recovery has no open compaction on the committed prefix");
        }
        (state.recoveries ??= []).push({ ...recovery, startSeq: start.seq });
        this.save();
      },
      stagePressure(route, tools, tokenBudget, from) {
        const turn = state.turn + 1;
        session.append("turn/start", { turn });
        const previous = session.requestHeader();
        const config = nativeModelConfig(from ?? route);
        session.append("request/header", {
          header: { config, ...(tools.length ? { tools } : {}) },
          reason: previous === undefined ? "initial" : previous.config.model === config.model ? "resume" : "change",
        });
        return {
          turn,
          checkpoint: () => {
            const start = session.snapshotEvents(session.seq - 1, session.seq)[0];
            if (start?.type !== "compaction/start" || start.data.turn !== turn) {
              throw new Error("DSH pressure compaction has no active projection turn");
            }
            state.turn = turn;
            state.pendingPressure = { turn, startSeq: start.seq };
            (state.pressures ??= []).push({
              rustTurn: identity.turn, route: routeLabel(route), tokenBudget, startSeq: start.seq,
              ...(from && { from: routeLabel(from) }),
            });
            view.save();
          },
          finish: error => {
            if (state.pendingPressure === undefined) return;
            const reason = error ? { kind: "error", error: { code: "AIOS_PRESSURE", message: error } }
              : { kind: "completed" };
            session.append("turn/end", { turn, reason });
            delete state.pendingPressure;
            view.save();
          },
        };
      },
      visible() {
        const messages = new Map(state.entries.map(entry => [entry.seq, entry.message]));
        return session.surface.nodes.map(seq => {
          if (messages.has(seq)) return messages.get(seq);
          const event = session.snapshotEvents(seq, seq + 1)[0];
          if (event?.type !== "user/message" || event.data.source.kind !== "compact-checkpoint"
              || event.data.content.some(part => part.type !== "text")) {
            throw new Error("unsupported DSH transcript replacement");
          }
          return { kind: "user", value: event.data.content.map(part => part.text).join("") };
        });
      },
    };
    try {
      if (state.pendingPressure) {
        const { turn, startSeq } = state.pendingPressure;
        const [start] = session.snapshotEvents(startSeq, startSeq + 1);
        if (start?.type !== "compaction/start" || start.data.turn !== turn) {
          throw new Error("invalid interrupted DSH pressure compaction");
        }
        session.append("compaction/end", { ...start.data, error: "AIOS pressure compaction was interrupted" });
        session.append("turn/end", { turn, reason: { kind: "interrupted" } });
        delete state.pendingPressure;
        view.save();
      }
      return view;
    } catch (error) {
      detach();
      throw error;
    }
  }
  return { open, close: () => db.close() };
}

function routeLabel({ provider, model }) {
  return { provider, model };
}
