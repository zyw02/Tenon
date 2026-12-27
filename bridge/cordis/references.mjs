// This contract does not request the one-step retain operation. The public
// helper uses the two-step path so a lost first response cannot leak a grant.
export const referenceGrant = Object.freeze({
  key: 'bridge.references', local: 'operations', version: '1.0',
  methods: Object.freeze(['invoke', 'reserve', 'claim', 'release']),
  arity: Object.freeze({ invoke: 2 }),
})

// Pass a bridge.references proxy obtained from a configured peer. Wrapping a
// handle preserves its grant; retaining one creates independent release rights.
export class ReferenceCleanupError extends AggregateError {
  constructor(claim, cleanup, retry) {
    super([claim, cleanup], 'reference confirmation and release both failed')
    this.name = 'ReferenceCleanupError'
    // Do not serialize the child grant into logs or business error data.
    Object.defineProperty(this, 'release', { value: retry })
  }
}

export function references(operations) {
  const bind = (handle, kind) => {
    const invoke = operation => operations.invoke(handle, operation)
    const retain = async () => {
      // A reply lost before claim leaves only a bounded, expiring token.
      const child = await operations.reserve(handle)
      try {
        await operations.claim(child)
        return bind(child, kind)
      } catch (error) {
        // The claim may have executed. Release only the known child.
        try {
          await operations.release(child)
        } catch (cleanup) {
          throw new ReferenceCleanupError(error, cleanup, () => operations.release(child))
        }
        throw error
      }
    }
    const release = () => operations.release(handle)
    if (kind === 'function') {
      return Object.freeze(Object.assign((...args) => invoke({ Call: args }), { retain, release, handle }))
    }
    if (kind === 'future') {
      return Object.freeze({ wait: () => invoke('Await'), retain, release, handle })
    }
    return Object.freeze({
      get: property => invoke({ Get: property }),
      method: (method, ...args) => invoke({ Method: [method, args] }),
      retain, release, handle,
    })
  }
  return Object.freeze({
    callback: handle => bind(handle, 'function'),
    object: handle => bind(handle, 'object'),
    future: handle => bind(handle, 'future'),
  })
}
