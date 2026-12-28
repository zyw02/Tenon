// Native service endpoint for one authenticated connection.
// Foundation only. Protocol state belongs to one actor. The reader never
// waits for a plugin's reply and is independent of cooperative executor jobs.
import Foundation

public enum PeerError: Error {
    case invalid, disconnected, unavailable, rejected, overloaded, timeout
}
private func check(_ ok: Bool) throws {
    if !ok { throw PeerError.invalid }
}
func valid(_ s: String) -> Bool {
    !s.isEmpty && s.utf8.count <= 192 &&
        s.trimmingCharacters(in: .whitespacesAndNewlines) == s &&
        s.rangeOfCharacter(from: .controlCharacters) == nil
}
private let jsonOptions: JSONSerialization.WritingOptions = [.fragmentsAllowed, .sortedKeys]
func encode(_ v: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: v, options: jsonOptions)
}
func parse(_ input: Data) throws -> Any {
    try JSONSerialization.jsonObject(with: input, options: .fragmentsAllowed)
}
private typealias Object = [String: Any]
private func object(_ data: Data) throws -> Object {
    guard let o = try parse(data) as? Object else { throw PeerError.invalid }
    return o
}

/// Explicitly public error data. Ordinary exceptions and diagnostics stay local.
public struct ApplicationError: Error, Sendable {
    public let name: String
    public let code: String
    public let message: String
    /// One serialized JSON value.
    public let data: Data

    public init(name: String, code: String, message: String, data: Data = Data("null".utf8)) {
        self.name = name
        self.code = code
        self.message = message
        self.data = data
    }

    private static func identifier(_ text: String) -> Bool {
        (1...128).contains(text.utf8.count) && text.utf8.allSatisfy { byte in
            (48...57).contains(byte) || (65...90).contains(byte) ||
                (97...122).contains(byte) || byte == 45 || byte == 46 || byte == 95
        }
    }

    fileprivate func detail() -> String? {
        guard Self.identifier(name), Self.identifier(code),
              !message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              data.count <= 8192, let payload = try? parse(data),
              let encoded = try? encode(["name": name, "code": code, "message": message, "data": payload]),
              encoded.count <= 8192 else { return nil }
        return String(data: encoded, encoding: .utf8)
    }

    fileprivate static func from(_ receipt: Object) -> ApplicationError? {
        guard receipt["stage"] as? String == "execution", receipt["started"] as? Bool == true,
              receipt["code"] as? String == "application_error", let text = receipt["message"] as? String,
              text.utf8.count <= 8192, let body = try? object(Data(text.utf8)), body.count == 4,
              let name = body["name"] as? String, let code = body["code"] as? String,
              let message = body["message"] as? String, let payload = body["data"],
              let data = try? encode(payload) else { return nil }
        let error = ApplicationError(name: name, code: code, message: message, data: data)
        return error.detail() == nil ? nil : error
    }
}

public struct Service: Sendable {
    public let key: String
    public let methods: [String: Int]
    public let major, minor: Int
    public let name: String?
    public init(_ key: String, methods: [String: Int], major: Int = 1, minor: Int = 0, name: String? = nil) {
        self.key = key; self.methods = methods; self.major = major; self.minor = minor; self.name = name
    }
    fileprivate var version: String { "\(major).\(minor)" }
    fileprivate var address: Address { Address(key: key, name: name, major: major) }
    fileprivate func validate() throws {
        try check(valid(key) && (name.map(valid) ?? true) && !methods.isEmpty &&
            methods.allSatisfy { valid($0.key) && (0...255).contains($0.value) } &&
            (0...65535).contains(major) && (0...65535).contains(minor))
    }
}
fileprivate struct Address: Hashable { let key: String; let name: String?; let major: Int }

public enum EventMode: String, Hashable, Sendable {
    case emit, parallel, serial, bail, waterfall
}
private let eventInbox = "bridge.inbox"
private let eventLease = UInt64.max
private let pathCapability = "bridge.paths"
private let nullData = Data("null".utf8)

public struct Event: Hashable, Sendable {
    public let name: String
    public let mode: EventMode
    public let major, minor: UInt16
    public init(_ name: String, _ mode: EventMode, major: UInt16 = 1, minor: UInt16 = 0) {
        self.name = name; self.mode = mode; self.major = major; self.minor = minor
    }
    fileprivate var version: String { "\(major).\(minor)" }
    fileprivate var offer: Object { ["name": name, "mode": mode.rawValue, "major": major, "minor": minor] }
    fileprivate func validate() throws {
        try check(valid(name) && !name.hasPrefix("internal/") && name != pathCapability)
    }
    fileprivate func accepts(_ event: Event) -> Bool {
        name == event.name && mode == event.mode && major == event.major && minor >= event.minor
    }
    fileprivate init(offer: Object) throws {
        guard let name = offer["name"] as? String,
              let raw = offer["mode"] as? String, let mode = EventMode(rawValue: raw),
              let major = offer["major"] as? UInt16, let minor = offer["minor"] as? UInt16,
              offer.count == 4 else { throw PeerError.invalid }
        self.init(name, mode, major: major, minor: minor)
        try validate()
    }
    fileprivate init(_ name: String, _ mode: EventMode, version: String) throws {
        let parts = version.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 2, let major = UInt16(parts[0]), let minor = UInt16(parts[1]),
              version == "\(major).\(minor)" else { throw PeerError.invalid }
        self.init(name, mode, major: major, minor: minor)
        try validate()
    }
}

public enum EventDecision: Equatable, Sendable {
    case proceed
    case stop(Data)
    fileprivate func wire() throws -> Data {
        switch self {
        case .proceed: return try encode(["action": "continue"])
        case .stop(let value): return try encode(["action": "stop", "value": parse(value)])
        }
    }
    fileprivate init(wire: Data) throws {
        let message = try object(wire)
        switch message["action"] as? String {
        case "continue" where message.count == 1: self = .proceed
        case "stop" where message.count == 2:
            guard let value = message["value"] else { throw PeerError.invalid }
            self = .stop(try encode(value))
        default: throw PeerError.invalid
        }
    }
}
public typealias EventNext = @Sendable () async throws -> Data

public struct Ctx: Sendable {
    fileprivate let request: @Sendable (String, String?, String, [Data]) async throws -> Data
    fileprivate let event: @Sendable (Event, Data, EventNext?) async throws -> Data
    /// Pass one JSON value per declared argument.
    public func call(_ service: String, _ method: String, _ args: [Data], name: String? = nil) async throws -> Data {
        try await request(service, name, method, args)
    }
    public func emit(_ topic: Event, _ payload: Data) async throws {
        try check(topic.mode == .emit)
        _ = try await event(topic, payload, nil)
    }
    public func parallel(_ topic: Event, _ payload: Data) async throws {
        try check(topic.mode == .parallel)
        _ = try await event(topic, payload, nil)
    }
    public func serial(_ topic: Event, _ payload: Data) async throws -> EventDecision {
        try check(topic.mode == .serial)
        return try EventDecision(wire: await event(topic, payload, nil))
    }
    /// The remote bail handler makes a synchronous decision, which the Swift caller awaits.
    public func bail(_ topic: Event, _ payload: Data) async throws -> EventDecision {
        try check(topic.mode == .bail)
        return try EventDecision(wire: await event(topic, payload, nil))
    }
    public func waterfall(_ topic: Event, _ payload: Data, terminal: @escaping EventNext) async throws -> Data {
        try check(topic.mode == .waterfall)
        return try await event(topic, payload, terminal)
    }
}
public protocol Handler: Sendable {
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data
    func close()
}
public extension Handler { func close() {} }

/// Listen to declared topics. Each payload and stop value contains one JSON value.
public protocol EventListener: Handler {
    func notice(_ topic: Event, payload: Data) throws
    func parallel(_ ctx: Ctx, _ topic: Event, payload: Data) async throws
    func serial(_ ctx: Ctx, _ topic: Event, payload: Data) async throws -> EventDecision
    func bail(_ topic: Event, payload: Data) throws -> EventDecision
    func waterfall(_ ctx: Ctx, _ topic: Event, payload: Data, next: @escaping EventNext) async throws -> Data
}
public extension EventListener {
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data { throw PeerError.unavailable }
    func notice(_ topic: Event, payload: Data) throws { throw PeerError.unavailable }
    func parallel(_ ctx: Ctx, _ topic: Event, payload: Data) async throws { throw PeerError.unavailable }
    func serial(_ ctx: Ctx, _ topic: Event, payload: Data) async throws -> EventDecision { throw PeerError.unavailable }
    func bail(_ topic: Event, payload: Data) throws -> EventDecision { throw PeerError.unavailable }
    func waterfall(_ ctx: Ctx, _ topic: Event, payload: Data, next: @escaping EventNext) async throws -> Data {
        throw PeerError.unavailable
    }
}
public struct Plugin: Sendable {
    let provide: Service?
    let inject: [Service]
    let sendEvents, receiveEvents: [Event]
    // A companion service has its own lease but shares the plugin's activation.
    let companion: Service?
    let start: @Sendable (Data) throws -> (any Handler, (any Handler)?)
    init(provide: Service, companion: Service, inject: [Service], sendEvents: [Event], receiveEvents: [Event],
         start: @escaping @Sendable (Data) throws -> (any Handler, any Handler)) {
        self.provide = provide; self.inject = inject; self.companion = companion
        self.sendEvents = sendEvents; self.receiveEvents = receiveEvents
        self.start = { try start($0) }
    }
    public init(provide: Service? = nil, inject: [Service] = [], sendEvents: [Event] = [], receiveEvents: [Event] = [],
                start: @escaping @Sendable (Data) throws -> any Handler) {
        self.provide = provide; self.inject = inject; self.companion = nil
        self.start = { (try start($0), nil) }
        self.sendEvents = sendEvents; self.receiveEvents = receiveEvents
    }
}

private final class Instance {
    let config: Data
    let leases: [UInt64]
    let plugin: Plugin
    let target: any Handler
    let companion: (any Handler)?
    let lease: UInt64
    var calls = 0
    var retired = false
    init(_ config: Data, _ leases: [UInt64], _ plugin: Plugin, _ lease: UInt64) throws {
        self.config = config; self.leases = leases; self.plugin = plugin; self.lease = lease
        (target, companion) = try plugin.start(config)
        if !plugin.receiveEvents.isEmpty && !(target is any EventListener) {
            companion?.close()
            target.close()
            throw PeerError.invalid
        }
    }
    func retire() { retired = true; companion?.close(); if calls == 0 { target.close() } }
    func release() { calls -= 1; if calls == 0 && retired { target.close() } }
}
private struct Ticket: Equatable, Sendable {
    let seq, lease: UInt64
    let version: String
}
private struct Remote: Equatable {
    let lease: UInt64
    let methods: [String: Int]
    let minor: Int
    let path: [String]
}
private struct Job {
    let ticket: Ticket
    let instance: Instance?
    let work: Task<Void, Never>
}
private struct CallRef: Sendable {
    let rid: String
    let ticket: Ticket
    let deadline: Int64
}
private struct Step {
    let parent: String
    let run: EventNext
    var child: String?
}
private actor OneStep {
    let run: EventNext
    var used = false
    init(_ run: @escaping EventNext) { self.run = run }
    func call() async throws -> Data {
        guard !used else { throw PeerError.rejected }
        used = true
        return try await run()
    }
}
private struct Pending {
    let ticket: Ticket
    let reply: CheckedContinuation<Data, Error>
    let timer: Task<Void, Never>
}
private func bytes<T: FixedWidthInteger>(_ v: T) -> Data { withUnsafeBytes(of: v.bigEndian) { Data($0) } }
struct Frame: Sendable {
    let tag: UInt8
    let seq, lease: UInt64
    let payload: Data
    static func length(_ header: Data, limit: Int) throws -> Int {
        guard header.count >= 4 else { throw PeerError.disconnected }
        let len = Int(header.prefix(4).reduce(UInt32(0)) { ($0 << 8) + UInt32($1) })
        try check((17...limit).contains(len))
        return len + 4
    }

    static func decode(_ h: Data, _ data: Data) throws -> Frame {
        guard h.count == 21 else { throw PeerError.disconnected }
        func n(_ a: Int) -> UInt64 {
            h.dropFirst(a).prefix(8).reduce(UInt64(0)) { ($0 << 8) + UInt64($1) }
        }
        return Frame(tag: h[h.startIndex + 4], seq: n(5), lease: n(13), payload: data)
    }

    static func read(_ input: FileHandle, _ limit: Int) async throws -> Frame {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global().async {
                do {
                    let h = input.readData(ofLength: 21)
                    guard h.count == 21 else { throw PeerError.disconnected }
                    let count = try length(h, limit: limit) - 21
                    let data = input.readData(ofLength: count)
                    guard data.count == count else { throw PeerError.disconnected }
                    continuation.resume(returning: try decode(h, data))
                } catch { continuation.resume(throwing: error) }
            }
        }
    }
}

public actor Bridge {
    private let id, peer, scope: String
    private let plugins: [String: Plugin]
    private let sendEvents: Set<Event>
    private let receiveEvents: [String: Event]
    private let output: @Sendable (Data) throws -> Void
    private var serving = false
    private var limit = 1 << 20
    private var remoteScope = ""
    private var epoch: UInt64 = 0
    private var leases: UInt64 = 0, revision: UInt64 = 0, highest: UInt64 = 0
    private var incoming: UInt64 = 0, selected: UInt64 = 0, confirmed: UInt64 = 0
    private var issued: UInt64 = 0, sent: UInt64 = 0
    private var active = [String: Instance]()
    private var available = [Address: Remote]()
    private var rows = [String: Data]()
    private var waiting = [String]()
    private var pending = [String: Pending]()
    private var running = [String: Job]()
    private var eventRoutes = [Event: [[String]]]()
    private var continuations = [String: Step]()
    private var notified: UInt64 = 0, noticeCount: UInt64 = 0, eventSeq: UInt64 = 0
    private var used = 0
    private var closed = false

    public init(id: String, scope: String, peer: String, output: FileHandle, plugins: [String: Plugin]) throws {
        try self.init(id: id, scope: scope, peer: peer, write: { try output.write(contentsOf: $0) }, plugins: plugins)
    }
    init(id: String, scope: String, peer: String, write: @escaping @Sendable (Data) throws -> Void,
         plugins: [String: Plugin]) throws {
        try check(valid(id) && valid(peer) && valid(scope) && id != peer)
        var known = Set<Address>()
        var sends = Set<Event>(), receives = [String: Event]()
        for (alias, p) in plugins {
            try check(valid(alias))
            for provides in [p.provide, p.companion].compactMap({ $0 }) {
                try check(provides.key != eventInbox && known.insert(provides.address).inserted)
                try provides.validate()
            }
            for item in p.inject {
                try check(item.key != eventInbox)
                try item.validate()
            }
            var local = [String: Event]()
            for event in p.sendEvents {
                try event.validate()
                try check(local.updateValue(event, forKey: event.name) == nil)
                sends.insert(event)
            }
            for event in p.receiveEvents {
                try event.validate()
                try check(receives[event.name] == nil && (local[event.name] ?? event) == event)
                receives[event.name] = event
            }
        }
        self.id = id; self.scope = scope; self.peer = peer; self.output = write; self.plugins = plugins
        sendEvents = sends; receiveEvents = receives
    }
    public static func stdio(_ plugins: [String: Plugin]) async throws {
        let env = ProcessInfo.processInfo.environment
        let endpoint = try Bridge(id: env["BRIDGE_ID"] ?? "", scope: env["BRIDGE_SCOPE"] ?? "",
            peer: env["BRIDGE_PEER"] ?? "", output: .standardOutput, plugins: plugins)
        try await endpoint.serve(.standardInput)
    }

    private func write(_ tag: UInt8, _ seq: UInt64, _ body: Object? = nil, lease: UInt64 = 0) throws {
        guard !closed else { throw PeerError.disconnected }
        let payload = try body.map(encode) ?? Data()
        guard payload.count + 17 <= limit else { throw PeerError.overloaded }
        var data = bytes(UInt32(payload.count + 17))
        data.append(tag); data.append(bytes(seq)); data.append(bytes(lease)); data.append(payload)
        try output(data)
    }
    private func publish() throws {
        var services = [Object]()
        for i in active.keys.sorted().compactMap({ active[$0] }) {
            for (index, service) in [i.plugin.provide, i.plugin.companion].enumerated() {
                guard let s = service else { continue }
                let key: Object = ["service": s.key, "major": s.major, "name": s.name as Any? ?? NSNull()]
                services.append(["key": key, "minor": s.minor, "methods": s.methods,
                                 "lease": i.lease + UInt64(index), "path": [id]])
            }
        }
        revision += 1
        var topics = active.keys.sorted().compactMap { active[$0] }
            .flatMap { $0.plugin.receiveEvents.map(\.offer) }
        if !sendEvents.isEmpty || !receiveEvents.isEmpty {
            topics.append(Event(pathCapability, .emit).offer)
        }
        try write(2, revision, ["plugins": plugins.keys.sorted(), "services": services, "topics": topics])
    }
    private func select(_ desired: [String: Data]) throws -> Bool {
        var next = [String: Instance](), staged = [Instance](), missing = [String]()
        do {
            for alias in desired.keys.sorted() {
                guard let plugin = plugins[alias], let config = desired[alias] else { throw PeerError.rejected }
                let bindings = plugin.inject.compactMap { s -> UInt64? in
                    guard let o = available[s.address], o.minor >= s.minor,
                        s.methods.allSatisfy({ o.methods[$0.key] == $0.value }) else { return nil }
                    return o.lease
                }
                if bindings.count != plugin.inject.count { missing.append(alias); continue }
                if let old = active[alias], old.config == config && old.leases == bindings {
                    next[alias] = old
                } else {
                    let count: UInt64 = plugin.companion == nil ? 1 : 2
                    try check(leases < eventLease - count)
                    let i = try Instance(config, bindings, plugin, leases + 1)
                    leases += count
                    staged.append(i); next[alias] = i
                }
            }
        } catch {
            for i in staged { i.retire() }
            return false
        }
        let before = active
        rows = desired; waiting = missing; active = next
        for (name, old) in before where active[name] !== old { old.retire() }
        if !staged.isEmpty || before.count != active.count { try publish() }
        return true
    }
    private func catalog(_ n: UInt64, _ body: Object) throws {
        if n <= incoming { return }
        guard let services = body["services"] as? [Object] else { throw PeerError.invalid }
        var seen = Set<UInt64>(), offers = [Address: Remote]()
        for o in services {
            guard let key = o["key"] as? Object, let k = key["service"] as? String,
                  let major = key["major"] as? Int, let minor = o["minor"] as? Int,
                  let methods = o["methods"] as? [String: Int], let path = o["path"] as? [String],
                  let lease = o["lease"] as? UInt64 else { throw PeerError.invalid }
            let address = Address(key: k, name: key["name"] as? String, major: major)
            let remote = Remote(lease: lease, methods: methods, minor: minor, path: path)
            try check(k != eventInbox && lease > 0 && lease < eventLease &&
                seen.insert(lease).inserted && offers[address] == nil &&
                (lease > highest || available[address] == remote) && path.count <= 8 &&
                path.last == peer && !path.contains(id) && Set(path).count == path.count)
            offers[address] = remote
        }
        try eventCatalog(body)
        highest = max(highest, seen.max() ?? 0)
        available = offers
        if incoming == 0 { try write(3, 1, [:]) }
        incoming = n
        let before = waiting
        try check(try select(rows))
        if confirmed != 0 && before != waiting {
            try write(4, confirmed, ["accepted": true, "waiting": waiting])
        }
    }
    private func base(_ kind: String, _ rid: String, _ version: String) -> Object {
        ["protocolVersion": "0.1", "kind": kind, "requestId": rid, "version": version,
         "source": id, "revision": 1, "scopeId": scope]
    }
    private func endCallback(_ rid: String) {
        if let p = pending.removeValue(forKey: rid) {
            p.timer.cancel()
            p.reply.resume(throwing: PeerError.timeout)
            try? write(7, p.ticket.seq, base("cancel", rid, p.ticket.version), lease: p.ticket.lease)
        }
    }
    private func callback(_ parent: CallRef, _ key: String, _ name: String?, _ method: String,
                          _ args: [Data]) async throws -> Data {
        guard let job = running[parent.rid], job.ticket == parent.ticket, let caller = job.instance,
              let pos = caller.plugin.inject.firstIndex(where: {
                  $0.key == key && $0.name == name && $0.methods[method] == args.count
              }) else { throw PeerError.unavailable }
        let spec = caller.plugin.inject[pos]
        let payload: Data
        switch args.count {
        case 0: payload = nullData
        case 1: payload = args[0]
        default: payload = try encode(args.map(parse))
        }
        return try await callPeer(parent, key, method, payload, spec.version, name, caller.leases[pos])
    }

    private func callPeer(_ parent: CallRef, _ key: String, _ method: String, _ payload: Data,
                          _ version: String, _ name: String?, _ lease: UInt64,
                          step: (String, EventNext)? = nil) async throws -> Data {
        try Task.checkCancellation()
        guard !closed, pending.count < 1024, running[parent.rid]?.ticket == parent.ticket else {
            throw PeerError.unavailable
        }
        let remaining = parent.deadline - Int64(Date().timeIntervalSince1970 * 1000)
        guard remaining > 0 else { throw PeerError.timeout }
        sent += 1
        let keyID = "swift.\(sent)"
        let rid = keyID == parent.rid ? keyID + ".child" : keyID
        let t = Ticket(seq: sent, lease: lease, version: version)
        var body = base("request", rid, version)
        body["key"] = key; body["method"] = method; body["name"] = name
        body["payload"] = try parse(payload)
        body["parentRequestId"] = parent.rid
        body["deadline"] = parent.deadline
        if let (id, resume) = step { continuations[id] = Step(parent: rid, run: resume, child: nil) }
        defer {
            if let (id, _) = step, let child = continuations.removeValue(forKey: id)?.child {
                running[child]?.work.cancel()
            }
        }
        try write(5, t.seq, body, lease: lease)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let alarm = Task {
                    do { try await Task.sleep(for: .milliseconds(remaining)) } catch { return }
                    endCallback(rid)
                }
                pending[rid] = Pending(ticket: t, reply: continuation, timer: alarm)
            }
        } onCancel: {
            Task { await self.endCallback(rid) }
        }
    }

    private func eventCatalog(_ body: Object) throws {
        if sendEvents.isEmpty && receiveEvents.isEmpty { return }
        guard let topics = (body["topics"] ?? []) as? [Object], topics.count <= 4096,
              let listeners = (body["listeners"] ?? []) as? [Object], listeners.count <= 4096 else {
            throw PeerError.invalid
        }
        var names = Set<String>()
        var candidates = [(Event, [String])]()
        for offer in topics {
            guard let name = offer["name"] as? String, names.insert(name).inserted else {
                throw PeerError.invalid
            }
            if name == pathCapability {
                try check(offer.count == 4 && offer["mode"] as? String == "emit" &&
                    offer["major"] as? Int == 1 && offer["minor"] as? Int == 0)
            } else {
                candidates.append((try Event(offer: offer), [peer]))
            }
        }
        try check(listeners.isEmpty || names.contains(pathCapability))
        for entry in listeners {
            guard let offer = entry["topic"] as? Object, let path = entry["path"] as? [String] else {
                throw PeerError.invalid
            }
            try check((2...8).contains(path.count) && path.allSatisfy(valid) &&
                Set(path).count == path.count && path.last == peer && !path.contains(id))
            candidates.append((try Event(offer: offer), path))
        }
        candidates.sort { first, second in
            if first.1.count != second.1.count { return first.1.count < second.1.count }
            return first.1.lexicographicallyPrecedes(second.1)
        }
        var routes = [Event: [[String]]]()
        for event in sendEvents {
            var origins = Set<String>()
            for (topic, path) in candidates where topic.accepts(event) {
                if origins.insert(path[0]).inserted { routes[event, default: []].append(Array(path.dropLast())) }
            }
        }
        eventRoutes = routes
    }

    private func eventMessage(_ event: Event, _ payload: Data, _ route: [String]) throws -> Object {
        var message: Object = ["protocolVersion": "0.1", "source": id, "revision": 1, "scopeId": scope,
                               "version": event.version, "payload": try parse(payload)]
        if !route.isEmpty { message["route"] = route }
        switch event.mode {
        case .emit, .parallel:
            message["kind"] = "event"; message["topic"] = event.name
        case .serial, .bail, .waterfall:
            eventSeq += 1
            message["kind"] = "hook"; message["phase"] = event.mode.rawValue; message["hook"] = event.name
            message["requestId"] = "swift-event.\(eventSeq)"
        }
        return message
    }

    private func deliver(_ parent: CallRef, _ event: Event, _ payload: Data,
                         _ route: [String], next: EventNext? = nil) async throws -> Data {
        let message = try eventMessage(event, payload, route)
        let step = next.flatMap { resume in (message["requestId"] as? String).map { ($0, resume) } }
        return try await callPeer(parent, eventInbox, "deliver", encode(message), "1.0", id, eventLease, step: step)
    }

    private func waterfall(_ parent: CallRef, _ event: Event, _ payload: Data,
                           _ routes: ArraySlice<[String]>, _ terminal: @escaping EventNext) async throws -> Data {
        guard let first = routes.first else { return try await terminal() }
        return try await deliver(parent, event, payload, first) {
            try await self.waterfall(parent, event, payload, routes.dropFirst(), terminal)
        }
    }

    private func dispatch(_ parent: CallRef, _ event: Event, _ payload: Data, _ terminal: EventNext?) async throws -> Data {
        try Task.checkCancellation()
        guard let job = running[parent.rid], job.ticket == parent.ticket,
              let sender = job.instance, sender.plugin.sendEvents.contains(event) else { throw PeerError.rejected }
        let routes = eventRoutes[event] ?? []
        switch event.mode {
        case .emit:
            for route in routes {
                var message = try eventMessage(event, payload, route)
                message["sequence"] = notified + 1
                try write(8, notified + 1, message)
                notified += 1
            }
            return nullData
        case .parallel:
            let deliverOne: @Sendable (Int) async -> (Int, (any Error)?) = { index in
                do {
                    _ = try await self.deliver(parent, event, payload, routes[index])
                    return (index, nil)
                } catch {
                    return (index, error)
                }
            }
            let error = await withTaskGroup(of: (Int, (any Error)?).self) { group in
                var next = 0
                var first: (Int, any Error)?
                while next < min(32, routes.count) {
                    let index = next
                    next += 1
                    group.addTask { await deliverOne(index) }
                }
                while let (index, failure) = await group.next() {
                    if let failure, index < (first?.0 ?? Int.max) { first = (index, failure) }
                    if next < routes.count && !Task.isCancelled {
                        let index = next
                        next += 1
                        group.addTask { await deliverOne(index) }
                    }
                }
                return first?.1
            }
            if let error { throw error }
            try Task.checkCancellation()
            return nullData
        case .serial, .bail:
            for route in routes {
                let result = try await deliver(parent, event, payload, route)
                if try EventDecision(wire: result) != .proceed { return result }
            }
            return try EventDecision.proceed.wire()
        case .waterfall:
            guard let terminal else { throw PeerError.invalid }
            return try await waterfall(parent, event, payload, routes[...], terminal)
        }
    }

    private func result(_ rid: String, _ t: Ticket, _ value: Data?, _ code: String, _ started: Bool,
                        _ fault: ApplicationError? = nil) throws {
        if closed { return }
        var body = base("response", rid, t.version)
        if let data = value, data.count + 512 < limit, let payload = try? parse(data) {
            body["status"] = "ok"; body["payload"] = payload
        } else {
            body["status"] = "error"
            if started, let detail = fault?.detail(), let wire = try? encode(detail), wire.count + 512 < limit {
                body["error"] = ["code": "application_error", "message": detail, "started": true, "stage": "execution"] as Object
            } else {
                body["error"] = ["code": code, "message": code, "started": started,
                                 "stage": started ? "execution" : "admission"] as Object
            }
        }
        try write(6, t.seq, body, lease: t.lease)
    }
    private func service(_ frame: Frame, _ body: Object) throws {
        guard let rid = body["requestId"] as? String, valid(rid), let version = body["version"] as? String,
              body["kind"] as? String == ["request", "response", "cancel"][Int(frame.tag)-5],
              body["source"] as? String == peer, body["scopeId"] as? String == remoteScope,
              body["revision"] as? UInt64 == epoch, body["protocolVersion"] as? String == "0.1",
              body["parentRequestId"] as? String != rid else { throw PeerError.invalid }
        let t = Ticket(seq: frame.seq, lease: frame.lease, version: version)
        if frame.tag == 6 {
            if let p = pending[rid] {
                try check(p.ticket == t)
                let data = try body["payload"].map(encode)
                pending[rid] = nil; p.timer.cancel()
                if let data, body["status"] as? String == "ok" { p.reply.resume(returning: data) }
                else if body["status"] as? String == "error", let error = body["error"] as? Object,
                        let publicError = ApplicationError.from(error) { p.reply.resume(throwing: publicError) }
                else { p.reply.resume(throwing: PeerError.rejected) }
            }
            return
        }
        if frame.tag == 7 {
            if let job = running[rid] { try check(job.ticket == t); job.work.cancel() }
            return
        }
        try check(frame.seq > issued && running[rid] == nil)
        issued = frame.seq
        if frame.lease == eventLease {
            return try inbox(frame, body, rid, t)
        }
        let parts = version.split(separator: ".", omittingEmptySubsequences: false).compactMap { Int($0) }
        guard let instance = active.values.first(where: {
                  $0.lease == frame.lease || ($0.companion != nil && $0.lease + 1 == frame.lease)
              }),
              let provides = instance.lease == frame.lease ? instance.plugin.provide : instance.plugin.companion,
              let handler = instance.lease == frame.lease ? instance.target : instance.companion,
              let key = body["key"] as? String, key == provides.key,
              body["name"] as? String == provides.name, parts.count == 2,
              parts[0] == provides.major, (0...provides.minor).contains(parts[1]),
              let method = body["method"] as? String, let count = provides.methods[method],
              let payload = body["payload"], count != 0 || payload is NSNull,
              count < 2 || (payload as? [Any])?.count == count else {
            return try result(rid, t, nil, "revoked", false)
        }
        let data = try encode(payload)
        _ = try admit(frame, body, rid, t, instance) { ctx, _ in
            try await handler.handle(ctx, method: method, payload: data)
        }
    }

    private func owner(_ message: Object, notification: Bool) throws -> (Event, Instance?) {
        guard message["protocolVersion"] as? String == "0.1",
              message["source"] as? String == peer, message["scopeId"] as? String == remoteScope,
              message["revision"] as? UInt64 == epoch, message["payload"] != nil,
              ((message["route"] ?? [String]()) as? [String]) == [],
              let version = message["version"] as? String else { throw PeerError.invalid }
        let event: Event
        switch message["kind"] as? String {
        case "event":
            guard let topic = message["topic"] as? String,
                  notification == (message["sequence"] != nil) else { throw PeerError.invalid }
            event = try Event(topic, notification ? .emit : .parallel, version: version)
        case "hook" where !notification:
            guard let topic = message["hook"] as? String,
                  let phase = message["phase"] as? String, let mode = EventMode(rawValue: phase),
                  [.serial, .bail, .waterfall].contains(mode),
                  let ticket = message["requestId"] as? String, valid(ticket),
                  message["sequence"] == nil else { throw PeerError.invalid }
            event = try Event(topic, mode, version: version)
        default: throw PeerError.invalid
        }
        guard let grant = receiveEvents[event.name], grant.accepts(event) else { throw PeerError.rejected }
        return (event, active.values.first { $0.plugin.receiveEvents.contains(grant) })
    }

    private func notification(_ frame: Frame) throws {
        let message = try object(frame.payload)
        try check(frame.seq == noticeCount + 1 && message["sequence"] as? UInt64 == frame.seq)
        let (event, instance) = try owner(message, notification: true)
        noticeCount = frame.seq
        if let listener = instance?.target as? any EventListener, let payload = message["payload"] {
            try listener.notice(event, payload: encode(payload))
        }
    }

    private func inbox(_ frame: Frame, _ body: Object, _ rid: String, _ t: Ticket) throws {
        guard body["key"] as? String == eventInbox, body["name"] as? String == peer,
              t.version == "1.0" else { return try result(rid, t, nil, "revoked", false) }
        switch body["method"] as? String {
        case "deliver":
            guard let message = body["payload"] as? Object else { throw PeerError.invalid }
            let (event, instance): (Event, Instance?)
            do { (event, instance) = try owner(message, notification: false) }
            catch PeerError.rejected { return try result(rid, t, nil, "revoked", false) }
            guard let instance, let listener = instance.target as? any EventListener,
                  let raw = message["payload"] else { return try result(rid, t, nil, "revoked", false) }
            let payload = try encode(raw)
            let ticket = message["requestId"] as? String
            _ = try admit(frame, body, rid, t, instance) { ctx, parent in
                switch event.mode {
                case .parallel:
                    try await listener.parallel(ctx, event, payload: payload)
                    return nullData
                case .serial: return try await listener.serial(ctx, event, payload: payload).wire()
                case .bail: return try listener.bail(event, payload: payload).wire()
                case .waterfall:
                    guard let ticket else { throw PeerError.invalid }
                    let next = OneStep {
                        try await self.callPeer(parent, eventInbox, "proceed", encode(ticket), "1.0", self.id, eventLease)
                    }
                    return try await listener.waterfall(ctx, event, payload: payload, next: next.call)
                case .emit: throw PeerError.invalid
                }
            }
        case "proceed":
            guard let id = body["payload"] as? String, var step = continuations[id],
                  body["parentRequestId"] as? String == step.parent, step.child == nil else {
                return try result(rid, t, nil, "revoked", false)
            }
            let resume = step.run
            if try admit(frame, body, rid, t, nil, { _, _ in try await resume() }) {
                step.child = rid
                continuations[id] = step
            }
        default: try result(rid, t, nil, "revoked", false)
        }
    }

    private func admit(_ frame: Frame, _ body: Object, _ rid: String, _ t: Ticket, _ instance: Instance?,
                       _ operation: @escaping @Sendable (Ctx, CallRef) async throws -> Data) throws -> Bool {
        let charge = frame.payload.count + 17
        if used + charge > 8 << 20 || running.count >= 1024 {
            try result(rid, t, nil, "queue_full", false)
            return false
        }
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        let ms = min(now+30000, body["deadline"] as? Int64 ?? now+30000)
        if ms <= now {
            try result(rid, t, nil, "deadline", false)
            return false
        }
        let parent = CallRef(rid: rid, ticket: t, deadline: ms)
        let ctx = Ctx(request: { key, name, method, args in
            try await self.callback(parent, key, name, method, args)
        }, event: { event, payload, terminal in
            try await self.dispatch(parent, event, payload, terminal)
        })
        used += charge
        instance?.calls += 1
        let work = Task { () -> Void in
            let alarm = Task {
                do { try await Task.sleep(for: .milliseconds(ms-now)) } catch { return }
                if running[rid]?.ticket == t { running[rid]?.work.cancel() }
            }
            var value: Data?
            var fault: ApplicationError?
            do {
                if !Task.isCancelled { value = try await operation(ctx, parent) }
            } catch let error as ApplicationError {
                fault = error
            } catch {
                // Keep plugin diagnostics local.
            }
            alarm.cancel()
            try? result(rid, t, value, Task.isCancelled ? "cancelled" : "execution", true,
                        Task.isCancelled ? nil : fault)
            running.removeValue(forKey: rid)?.instance?.release()
            used -= charge
        }
        running[rid] = Job(ticket: t, instance: instance, work: work)
        return true
    }
    private func accept(_ f: Frame) throws {
        try check((5...7).contains(f.tag) == (f.lease != 0))
        if epoch == 0 {
            let h = try object(f.payload)
            guard f.tag == 1, f.seq == 0, h["sender"] as? String == peer, h["recipient"] as? String == id,
                  h["protocol"] as? String == "bridge/1", let v = h["epoch"] as? UInt64, v > 0,
                  let s = h["scope"] as? String, valid(s), let n = h["maxFrame"] as? Int, n >= 1024 else {
                throw PeerError.invalid
            }
            limit = min(limit, n); remoteScope = s; epoch = v
            return try publish()
        }
        try check(f.seq > 0)
        switch f.tag {
        case 2: try catalog(f.seq, object(f.payload))
        case 3:
            try check(incoming > 0 && f.seq > selected)
            selected = f.seq
            let ok = try select(object(f.payload).mapValues(encode))
            if ok { confirmed = selected }
            try write(4, selected, ["accepted": ok, "waiting": ok ? waiting : []])
        case 4:
            let ack = try object(f.payload)
            try check(f.seq == 1 && ack["accepted"] as? Bool == true && (ack["waiting"] as? [String]) == [])
        case 5...7: try service(f, object(f.payload))
        case 8: try notification(f)
        case 9: try check(f.payload.isEmpty); try write(10, f.seq)
        case 11: try check(f.seq == 1 && f.payload.isEmpty); try write(11, 1); closed = true
        default: throw PeerError.invalid
        }
    }
    private func shutdown() async {
        closed = true
        for p in pending.values { p.timer.cancel(); p.reply.resume(throwing: PeerError.disconnected) }
        pending.removeAll()
        let jobs = running.values.map { $0.work }
        for work in jobs { work.cancel() }
        for i in active.values { i.retire() }
        active.removeAll()
        for work in jobs { await work.value }
    }
    /// Serve one authenticated connection. The caller owns the handles.
    public func serve(_ input: FileHandle) async throws {
        try await readLoop { try await Frame.read(input, $0) }
    }

    func readLoop(_ next: @Sendable (Int) async throws -> Frame) async throws {
        guard !closed, !serving else { throw PeerError.invalid }
        serving = true
        do {
            try Task.checkCancellation()
            try write(1, 0, ["protocol": "bridge/1", "sender": id, "recipient": peer,
                             "epoch": 1, "maxFrame": limit, "scope": scope])
            while !closed {
                let f = try await next(epoch == 0 ? 4096 : limit)
                try Task.checkCancellation()
                try accept(f)
            }
        } catch {
            await shutdown()
            throw error
        }
        await shutdown()
    }
}
