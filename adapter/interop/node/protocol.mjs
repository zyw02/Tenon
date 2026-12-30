export const MAX_FRAME_BYTES = 1024 * 1024;
export const MAX_BUFFERED_BYTES = 4 * 1024 * 1024;

export const PROTOCOL_CODES = new Set([
  "invalid_request",
  "unsupported",
  "permission_denied",
  "dependency_unavailable",
  "binding_retired",
  "would_deadlock",
  "deadline_exceeded",
  "cancelled",
  "outcome_unknown",
  "queue_full",
  "too_large",
  "internal",
]);

export function protocolError(code, message, options = {}) {
  const error = new Error(message, options.cause === undefined ? undefined : { cause: options.cause });
  error.code = code;
  error.stage = options.stage ?? "execution";
  error.started = options.started ?? true;
  if (options.name) error.name = options.name;
  return error;
}

export function abortError(reason) {
  if (reason instanceof Error && reason.name === "AbortError" && reason.code === "cancelled") return reason;
  const error = protocolError("cancelled", reason instanceof Error ? reason.message : "Request aborted", {
    stage: "execution",
    started: true,
    name: "AbortError",
    cause: reason,
  });
  return error;
}

const MAX_ERROR_METADATA_LENGTH = 256;

function boundedMetadata(value) {
  return typeof value === "string" && value.length > 0 && value.length <= MAX_ERROR_METADATA_LENGTH
    ? value
    : undefined;
}

function domainCodeMetadata(value) {
  const bounded = boundedMetadata(value);
  return bounded !== undefined && !PROTOCOL_CODES.has(bounded) ? bounded : undefined;
}

export function errorObject(error, fallback = {}) {
  const code = PROTOCOL_CODES.has(error?.code) ? error.code : (fallback.code ?? "internal");
  const domainName = boundedMetadata(error?.domainName ?? error?.name);
  const domainCode = domainCodeMetadata(error?.domainCode) ?? domainCodeMetadata(error?.code);
  return {
    code,
    message: String(error?.message ?? error ?? "Unknown error"),
    stage: typeof error?.stage === "string" ? error.stage : (fallback.stage ?? "execution"),
    started: typeof error?.started === "boolean" ? error.started : (fallback.started ?? true),
    ...(domainName === undefined ? {} : { name: domainName }),
    ...(domainCode === undefined ? {} : { domainCode }),
  };
}

export function remoteError(error) {
  const code = PROTOCOL_CODES.has(error?.code) ? error.code : "internal";
  const domainName = boundedMetadata(error?.domainName ?? error?.name);
  const domainCode = domainCodeMetadata(error?.domainCode);
  const result = protocolError(
    code,
    String(error?.message ?? "Remote request failed"),
    {
      stage: typeof error?.stage === "string" ? error.stage : "execution",
      started: typeof error?.started === "boolean" ? error.started : null,
      ...(code === "cancelled" ? { name: "AbortError" } : {}),
    },
  );
  if (domainName !== undefined) result.domainName = domainName;
  if (domainCode !== undefined) result.domainCode = domainCode;
  return result;
}

export function frameLine(frame) {
  let json;
  try {
    json = JSON.stringify(frame);
  } catch (error) {
    throw protocolError("invalid_request", `Frame is not JSON serializable: ${error.message}`, {
      stage: "admission",
      started: false,
      cause: error,
    });
  }
  if (json === undefined) {
    throw protocolError("invalid_request", "Frame is not JSON serializable", {
      stage: "admission",
      started: false,
    });
  }
  const bytes = Buffer.byteLength(json, "utf8");
  if (bytes > MAX_FRAME_BYTES) {
    throw protocolError("too_large", `Frame has ${bytes} bytes; the limit is ${MAX_FRAME_BYTES}`, {
      stage: "admission",
      started: false,
    });
  }
  return `${json}\n`;
}

export class LineParser {
  #buffer = Buffer.alloc(0);
  #onFrame;
  #onError;
  #failed = false;

  constructor(onFrame, onError) {
    this.#onFrame = onFrame;
    this.#onError = onError;
  }

  push(chunk) {
    if (this.#failed) return;
    this.#buffer = this.#buffer.length === 0 ? Buffer.from(chunk) : Buffer.concat([this.#buffer, chunk]);
    while (true) {
      const newline = this.#buffer.indexOf(0x0a);
      if (newline < 0) {
        if (this.#buffer.length > MAX_FRAME_BYTES) this.#fail("Input frame exceeds 1 MiB");
        return;
      }
      const line = this.#buffer.subarray(0, newline);
      this.#buffer = this.#buffer.subarray(newline + 1);
      if (line.length === 0) continue;
      if (line.length > MAX_FRAME_BYTES) {
        this.#fail("Input frame exceeds 1 MiB");
        return;
      }
      try {
        const frame = JSON.parse(line.toString("utf8"));
        if (frame === null || typeof frame !== "object" || Array.isArray(frame)) {
          throw new Error("Frame must be a JSON object");
        }
        this.#onFrame(frame);
      } catch (error) {
        this.#fail(`Malformed frame: ${error.message}`, error);
        return;
      }
    }
  }

  #fail(message, cause) {
    if (this.#failed) return;
    this.#failed = true;
    this.#onError(protocolError("invalid_request", message, {
      stage: "admission",
      started: false,
      cause,
    }));
  }
}

export function isThenable(value) {
  return value !== null && (typeof value === "object" || typeof value === "function")
    && typeof value.then === "function";
}

export function hasOwn(value, key) {
  return Object.hasOwn(value, key);
}
