# Adapter-owned middleware counterexample

This is not an upstream third-party fixture. It exists only to test SDK
translation behavior that the unchanged dice-tool does not exercise:

- an original `tool.call` Hook delegates once and then throws;
- its `.catch` requires `next.called` and `next.error`, then replays;
- a native downstream DSH listener must execute exactly once;
- native metadata and `additionalContexts` must survive the delegation.

`native-policy.mjs` is test-only DSH overlay code and is never part of a live
OpenClaw or Claude plugin overlay.
