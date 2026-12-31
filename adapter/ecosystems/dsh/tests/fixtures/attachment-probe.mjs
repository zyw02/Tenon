import { createHash } from 'node:crypto';
import { appendFileSync } from 'node:fs';

export const name = 'unified-adapter-dsh-attachment-store-probe';
export const inject = ['attachments'];

function collectImageRefs(value, refs = new Map(), seen = new WeakSet()) {
  if (!value || typeof value !== 'object') return refs;
  if (seen.has(value)) return refs;
  seen.add(value);
  if (value.type === 'image' && typeof value.attachment?.attachmentId === 'string') {
    refs.set(value.attachment.attachmentId, value.attachment);
  }
  if (Array.isArray(value)) {
    for (const item of value) collectImageRefs(item, refs, seen);
  } else {
    for (const key of Object.keys(value)) collectImageRefs(value[key], refs, seen);
  }
  return refs;
}

/** Test-only proof that B's native store durably serves every emitted image ref. */
export function apply(ctx, config = {}) {
  if (typeof config.outputFile !== 'string' || config.outputFile.length === 0) {
    throw new Error('attachment-probe: config.outputFile must be a non-empty path');
  }
  ctx.on('tools/result', (exec, result) => {
    if (exec?.name !== 'read_image') return;
    const refs = [...collectImageRefs(result).values()];
    for (const ref of refs) {
      Promise.resolve()
        .then(() => ctx.attachments.readImage(ref))
        .then(loaded => {
          const bytes = Buffer.from(loaded.data);
          appendFileSync(config.outputFile, `${JSON.stringify({
            name: exec.name,
            ref: loaded.ref,
            byteLength: loaded.data.byteLength,
            bytesBase64: bytes.toString('base64'),
            bytesHex: bytes.toString('hex'),
            sha256Hex: createHash('sha256').update(bytes).digest('hex'),
          })}\n`);
        })
        .catch(error => {
          appendFileSync(config.outputFile, `${JSON.stringify({
            name: exec?.name ?? null,
            error: String(error?.message ?? error),
          })}\n`);
        });
    }
  });
}
