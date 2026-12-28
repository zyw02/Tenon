import Foundation

private let service = "bridge.references"
private let grant = Service(service, methods: ["invoke": 2, "reserve": 1, "claim": 1, "release": 1])
private let offer = Service(service, methods: grant.methods.merging(["retain": 1, "reap_reservation": 1]) { a, _ in a })

/// The handle is opaque. Copying it shares the same release rights.
public struct RemoteReference: Sendable {
    public static let dependency = grant
    public let handle: Data
    private let ctx: Ctx

    public init(_ ctx: Ctx, handle: Data) {
        self.ctx = ctx
        self.handle = handle
    }

    private func invoke(_ op: Data) async throws -> Data {
        try await ctx.call(service, "invoke", [handle, op])
    }
    public func call(_ args: Data) async throws -> Data {
        try await invoke(encode(["Call": parse(args)]))
    }
    public func get(_ name: String) async throws -> Data {
        try await invoke(encode(["Get": name]))
    }
    public func method(_ name: String, _ args: Data) async throws -> Data {
        try await invoke(encode(["Method": [name, parse(args)]]))
    }
    public func wait() async throws -> Data { try await invoke(encode("Await")) }
    public func reserve() async throws -> RemoteReference {
        let source = try Handle(json: handle)
        let wire = try await ctx.call(service, "reserve", [handle])
        let child = try Handle(json: wire)
        guard child.identity == source.identity, child.grant != source.grant else { throw PeerError.invalid }
        return RemoteReference(ctx, handle: wire)
    }
    public func claim() async throws { _ = try await ctx.call(service, "claim", [handle]) }
    public func release() async throws { _ = try await ctx.call(service, "release", [handle]) }

    /// If confirmation and cleanup both fail, keep the exact child for a later release.
    public struct Unconfirmed: Error, CustomStringConvertible {
        public let child: RemoteReference
        public var description: String { "reference confirmation and cleanup failed" }
    }
    public func retain() async throws -> RemoteReference {
        let child = try await reserve()
        do {
            try await child.claim()
            return child
        } catch {
            do { try await child.release() }
            catch { throw Unconfirmed(child: child) }
            throw error
        }
    }
}

public extension Plugin {
    /// Install one publisher per activation, retired with its service lease.
    static func publishingReferences(provide: Service, inject: [Service] = [],
                                     sendEvents: [Event] = [], receiveEvents: [Event] = [],
                                     capacity: Int = 64, timeout: Duration = .seconds(30),
                                     bufferedBytes: Int = 1 << 20,
                                     start: @escaping @Sendable (Data, ReferencePublisher) throws -> any Handler) -> Plugin {
        Plugin(provide: provide, companion: offer, inject: inject, sendEvents: sendEvents,
               receiveEvents: receiveEvents) { config in
            let refs = try ReferencePublisher(capacity, timeout, bufferedBytes)
            do { return (try start(config, refs), refs) }
            catch { refs.close(); throw error }
        }
    }
}

private typealias Token = [UInt8]
private func token() -> Token { (0..<16).map { _ in UInt8.random(in: 0...255) } }
private struct Handle: Codable, Hashable {
    let identity, grant: Token
    init(_ identity: Token = token()) { self.identity = identity; grant = token() }
    init(json: Data) throws {
        guard (try parse(json) as? [String: Any])?.count == 2 else { throw PeerError.invalid }
        self = try JSONDecoder().decode(Self.self, from: json)
        guard identity.count == 16 && grant.count == 16 else { throw PeerError.invalid }
    }
    func wire() throws -> Data { try JSONEncoder().encode(self) }
}

public enum ObjectOperation: Sendable {
    case get(String)
    case method(String, Data)
}

/// Each activation has a bounded table. All state mutations take the same lock.
/// Plugin callbacks, including task cancellation, run outside that lock.
public final class ReferencePublisher: Handler, @unchecked Sendable {
    public typealias Function = @Sendable (Ctx, Data) async throws -> Data
    public typealias ObjectHandler = @Sendable (Ctx, ObjectOperation) async throws -> Data
    private enum Target: Sendable {
        case function(Function)
        case object(ObjectHandler)
        case future
    }
    private struct Reservation {
        let source: Handle
        let until: ContinuousClock.Instant
    }
    private struct Future {
        let deadline: ContinuousClock.Instant
        let task, timer: Task<Void, Never>
        var result: Result<Data, PeerError>?
        var waiters = [UUID: CheckedContinuation<Data, any Error>]()
    }
    private let lock = NSLock()
    private let capacity, bufferedBytes: Int
    private let timeout: Duration
    private var closed = false
    private var grants = [Handle: Target]()
    private var pending = [Handle: Reservation]()
    private var futures = [Token: Future]()
    private var running = 0, used = 0, waiting = 0

    fileprivate init(_ capacity: Int, _ timeout: Duration, _ bufferedBytes: Int) throws {
        guard (1...65536).contains(capacity), (1...(1 << 30)).contains(bufferedBytes),
              timeout > .zero, timeout <= .milliseconds(Int32.max) else { throw PeerError.invalid }
        self.capacity = capacity; self.timeout = timeout; self.bufferedBytes = bufferedBytes
    }

    private func allocate(_ source: Handle? = nil, target: Target, reserve: Bool = false) throws -> Handle {
        guard !closed else { throw PeerError.disconnected }
        if grants.count + pending.count >= capacity {
            guard let expired = pending.first(where: { $0.value.until <= .now }) else { throw PeerError.overloaded }
            pending[expired.key] = nil
        }
        let h = Handle(source?.identity ?? token())
        guard grants[h] == nil, pending[h] == nil,
              source != nil || !grants.keys.contains(where: { $0.identity == h.identity }) else {
            throw PeerError.invalid
        }
        if let source, reserve {
            pending[h] = Reservation(source: source, until: .now + timeout)
        } else {
            grants[h] = target
        }
        return h
    }

    public func function(_ handler: @escaping Function) throws -> Data {
        try lock.withLock { try allocate(target: .function(handler)) }.wire()
    }
    public func object(_ handler: @escaping ObjectHandler) throws -> Data {
        try lock.withLock { try allocate(target: .object(handler)) }.wire()
    }
    public func future(_ duration: Duration, work: @escaping @Sendable () async throws -> Data) throws -> Data {
        guard duration > .zero, duration <= timeout else { throw PeerError.invalid }
        return try lock.withLock {
            guard running < capacity else { throw PeerError.overloaded }
            let h = try allocate(target: .future)
            let deadline = ContinuousClock.now + duration
            running += 1
            let task = Task.detached { [weak self] in
                let data = try? await work()
                self?.finish(h.identity, data: data, expired: false)
            }
            let timer = Task.detached { [weak self] in
                do { try await Task.sleep(until: deadline, clock: .continuous) } catch { return }
                self?.finish(h.identity, data: nil, expired: true)
            }
            futures[h.identity] = Future(deadline: deadline, task: task, timer: timer)
            return h
        }.wire()
    }

    private func finish(_ id: Token, data: Data?, expired: Bool) {
        let valid = data.map { $0.count <= bufferedBytes && (try? parse($0)) != nil } ?? false
        let cancel = lock.withLock { () -> Task<Void, Never>? in
            if !expired { running -= 1 }
            guard var f = futures[id], f.result == nil else { return nil }
            let result: Result<Data, PeerError>
            if expired || f.deadline <= .now { result = .failure(.timeout) }
            else if let data, data.count > bufferedBytes - used { result = .failure(.overloaded) }
            else if let data, valid { used += data.count; result = .success(data) }
            else { result = .failure(.rejected) }
            f.result = result
            for waiter in f.waiters.values { waiter.resume(with: result) }
            waiting -= f.waiters.count
            f.waiters.removeAll()
            futures[id] = f
            return expired ? f.task : f.timer
        }
        cancel?.cancel()
    }

    private func wait(_ id: Token) async throws -> Data {
        let ticket = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { waiter in
                lock.withLock {
                    if Task.isCancelled { waiter.resume(throwing: CancellationError()) }
                    else if let result = futures[id]?.result { waiter.resume(with: result) }
                    else if futures[id] == nil { waiter.resume(throwing: PeerError.rejected) }
                    else if waiting >= capacity { waiter.resume(throwing: PeerError.overloaded) }
                    else { waiting += 1; futures[id]?.waiters[ticket] = waiter }
                }
            }
        } onCancel: {
            self.lock.withLock {
                if let waiter = self.futures[id]?.waiters.removeValue(forKey: ticket) {
                    self.waiting -= 1
                    waiter.resume(throwing: CancellationError())
                }
            }
        }
    }

    private func remove(_ h: Handle, all: Bool) throws {
        // All grants to this identity share one target. Keep its captures alive
        // until after unlocking, as their deinitializers may call us again.
        var removed: Target?
        defer { withExtendedLifetime(removed) {} }
        let retired = try lock.withLock { () throws -> Future? in
            if all {
                removed = grants.first(where: { $0.key.identity == h.identity })?.value
                guard removed != nil else { throw PeerError.rejected }
                grants = grants.filter { $0.key.identity != h.identity }
                pending = pending.filter { $0.key.identity != h.identity }
            } else {
                if pending.removeValue(forKey: h) != nil { return nil }
                removed = grants.removeValue(forKey: h)
                guard removed != nil else { throw PeerError.rejected }
                pending = pending.filter { $0.value.source != h }
                if grants.keys.contains(where: { $0.identity == h.identity }) { return nil }
            }
            guard let f = futures.removeValue(forKey: h.identity) else { return nil }
            if case .success(let data) = f.result { used -= data.count }
            waiting -= f.waiters.count
            return f
        }
        if let retired { stop(retired) }
    }

    private func stop(_ f: Future) {
        for waiter in f.waiters.values { waiter.resume(throwing: PeerError.rejected) }
        f.timer.cancel(); f.task.cancel()
    }
    public func revoke(_ handle: Data) throws { try remove(Handle(json: handle), all: true) }
    public func close() {
        let (removed, retired) = lock.withLock {
            closed = true
            pending.removeAll()
            defer { grants.removeAll(); futures.removeAll() }
            return (grants, futures)
        }
        withExtendedLifetime(removed) { retired.values.forEach(stop) }
    }

    private func invoke(_ ctx: Ctx, _ h: Handle, _ operation: Data) async throws -> Data {
        try Task.checkCancellation()
        let target = lock.withLock { grants[h] }
        let op = try parse(operation)
        if case .future = target, op as? String == "Await" { return try await wait(h.identity) }
        guard let fields = op as? [String: Any], fields.count == 1 else { throw PeerError.invalid }
        switch target {
        case .function(let function):
            if let args = fields["Call"] { return try await function(ctx, encode(args)) }
        case .object(let object):
            if let name = fields["Get"] as? String, valid(name) { return try await object(ctx, .get(name)) }
            if let method = fields["Method"] as? [Any], method.count == 2,
               let name = method[0] as? String, valid(name) {
                return try await object(ctx, .method(name, encode(method[1])))
            }
        default: break
        }
        throw PeerError.rejected
    }

    public func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data {
        if method == "invoke" {
            guard let pair = try parse(payload) as? [Any], pair.count == 2 else { throw PeerError.invalid }
            return try await invoke(ctx, Handle(json: encode(pair[0])), encode(pair[1]))
        }
        let h = try Handle(json: payload)
        if method == "release" { try remove(h, all: false); return Data("null".utf8) }
        return try lock.withLock {
            guard !closed else { throw PeerError.disconnected }
            switch method {
            case "reserve", "retain":
                guard let target = grants[h] else { throw PeerError.rejected }
                return try allocate(h, target: target, reserve: method == "reserve").wire()
            case "claim":
                if grants[h] == nil {
                    guard let p = pending[h], p.until > .now, let target = grants[p.source] else {
                        throw PeerError.rejected
                    }
                    pending[h] = nil
                    grants[h] = target
                }
                return Data("null".utf8)
            case "reap_reservation":
                if let p = pending[h], p.until <= .now { pending[h] = nil }
                return try encode(grants[h] == nil && pending[h] == nil)
            default: throw PeerError.rejected
            }
        }
    }
}
