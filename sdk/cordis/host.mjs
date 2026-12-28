// The caller supplies its own Cordis realm. In particular an adapter must
// never load its own copy of Context in a worker running a DSH installation.
export async function activate(ctx, plugin, config, name = 'plugin') {
  const handle = ctx.plugin(plugin, config)
  try {
    const fiber = await handle
    if (fiber.state !== 2)
      throw new Error('inactive DSH component ' + name + '; check its native dependencies')
    return fiber
  } catch (error) {
    // Capture the handle before awaiting. A rejected startup can still own
    // effects and a registry entry. Do not orphan either in a shared worker.
    try {
      await handle.dispose()
    } catch (cleanup) {
      throw new AggregateError([error, cleanup], 'DSH activation and rollback both failed')
    }
    throw error
  }
}

export async function disposeAll(fibers) {
  const errors = []
  while (fibers.length) {
    const fiber = fibers.pop()
    try {
      await fiber.dispose()
    } catch (error) {
      errors.push(error)
    }
  }
  if (errors.length) throw new AggregateError(errors, 'DSH plugin cleanup failed')
}

export function createHostWith(Context) {
  return createHostAt(new Context())
}

export function createHostAt(ctx) {
  let closing
  function open() {
    if (closing) throw new Error('plugin host is closed')
  }
  return Object.freeze({
    ctx,
    // Do not make this async. The handle must remain usable while PENDING
    // and users must be able to dispose a plugin during its own startup.
    plugin(...args) {
      open()
      return ctx.plugin(...args)
    },
    activate(plugin, config, name) {
      open()
      return activate(ctx, plugin, config, name)
    },
    close() {
      // Root cleanup owns provisions, subscriptions, children and timers.
      // Re-entrant closes observe the very same completion.
      closing ??= Promise.resolve().then(() => ctx.fiber.dispose())
      return closing
    },
    [Symbol.asyncDispose]() {
      return this.close()
    },
  })
}
