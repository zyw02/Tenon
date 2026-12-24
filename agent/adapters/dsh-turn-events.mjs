import { isDeepStrictEqual } from "node:util";
import { appendHistory } from "./dsh-transcript.mjs";

const maxSessions = 64;

function endReason(status) {
  switch (status.state) {
    case "completed":
      return { kind: "completed" };
    case "failed":
      return { kind: "error", error: { code: "UNKNOWN", message: status.detail } };
    case "cancelled":
      return { kind: "aborted", reason: { kind: "legacy" } };
    case "interrupted":
      return { kind: "interrupted" };
    default:
      throw new Error("received a non-terminal Rust turn");
  }
}

export function openDshTurnEvents(sessions, Session, llm) {
  const views = new Map();

  function open(identity, committed) {
    // A new attachment after a gap has its own sequence namespace.
    const id = JSON.stringify([identity.agent, identity.session, identity.epoch, identity.turn]);
    const state = { entries: [], turn: 0 };
    const seed = Session.create(id);
    if (committed.length) appendHistory(seed, state, committed, llm);
    const session = sessions.prepare(id, { seed: seed.snapshotEvents() });
    const detach = sessions.enter(session);
    try {
      sessions.announce(session);
      return { session, state, epoch: identity.epoch, lastTicket: 0, detach };
    } catch (error) {
      detach();
      throw error;
    }
  }

  function retire(key) {
    const view = views.get(key);
    views.delete(key);
    view?.detach();
  }

  return {
    settle({ identity, status, messages, cursor }) {
      const key = JSON.stringify([identity.agent, identity.session]);
      if (!Number.isSafeInteger(cursor) || cursor < 0 || messages[cursor]?.kind !== "user") {
        throw new Error("invalid Rust turn cursor");
      }
      const reason = endReason(status);
      const committed = messages.slice(0, cursor);
      let view = views.get(key);
      if (view && (identity.epoch < view.epoch || identity.turn <= view.lastTicket)) return;
      if (view && (identity.epoch !== view.epoch
          || !isDeepStrictEqual(view.state.entries.map(entry => entry.message), committed))) {
        retire(key);
        view = undefined;
      }
      if (!view) {
        if (views.size === maxSessions) retire(views.keys().next().value);
        view = open(identity, committed);
      }
      views.delete(key);
      views.set(key, view);
      const { session, state } = view;
      if (reason.kind === "completed") {
        appendHistory(session, state, messages.slice(cursor), llm);
      } else {
        // Failed attempts have a terminal record but no model-visible messages.
        const turn = state.turn + 1;
        session.append([
          ["turn/start", { turn }],
          ["turn/end", { turn, reason }],
        ]);
        state.turn = turn;
      }
      view.lastTicket = identity.turn;
    },
    close() {
      for (const key of views.keys()) retire(key);
    },
  };
}
