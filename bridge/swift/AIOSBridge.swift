// AIOS service endpoint for an authenticated FileHandle pair.
// Foundation only. Protocol state belongs to one actor. The reader never
// waits for a plugin's reply and is independent of cooperative executor jobs.
import Foundation

public enum PeerError: Error {
    case invalid, disconnected, unavailable, rejected, overloaded, timeout
}
private func check(_ ok: Bool) throws {
    if !ok { throw PeerError.invalid }
}
private func valid(_ s: String) -> Bool {
    !s.isEmpty && s.utf8.count <= 192 &&
        s.trimmingCharacters(in: .whitespacesAndNewlines) == s &&
        s.rangeOfCharacter(from: .controlCharacters) == nil
}
private let jsonOptions: JSONSerialization.WritingOptions = [.fragmentsAllowed, .sortedKeys]
private func encode(_ v: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: v, options: jsonOptions)
}
private func parse(_ input: Data) throws -> Any {
    try JSONSerialization.jsonObject(with: input, options: .fragmentsAllowed)
}
private typealias Object = [String: Any]
private func object(_ data: Data) throws -> Object {
    guard let o = try parse(data) as? Object else { throw PeerError.invalid }
    return o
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
public struct Ctx: Sendable {
    fileprivate let request: @Sendable (String, String?, String, [Data]) async throws -> Data
    /// Pass one JSON value per declared argument.
    public func call(_ service: String, _ method: String, _ args: [Data], name: String? = nil) async throws -> Data {
        try await request(service, name, method, args)
    }
}
public protocol Handler: Sendable {
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data
    func close()
}
public extension Handler { func close() {} }
public struct Plugin: Sendable {
    let provide: Service
    let inject: [Service]
    let start: @Sendable (Data) throws -> any Handler
    public init(provide: Service, inject: [Service] = [],
                start: @escaping @Sendable (Data) throws -> any Handler) {
        self.provide = provide; self.inject = inject; self.start = start
    }
}

private final class Instance {
    let config: Data
    let leases: [UInt64]
    let plugin: Plugin
    let target: any Handler
    let lease: UInt64
    var calls = 0
    var retired = false
    init(_ config: Data, _ leases: [UInt64], _ plugin: Plugin, _ lease: UInt64) throws {
        self.config = config; self.leases = leases; self.plugin = plugin; self.lease = lease
        target = try plugin.start(config)
    }
    func retire() { retired = true; if calls == 0 { target.close() } }
    func release() { calls -= 1; if calls == 0 && retired { target.close() } }
}
private struct Ticket: Equatable {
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
    let instance: Instance
    let work: Task<Void, Never>
}
private struct Pending {
    let ticket: Ticket
    let reply: CheckedContinuation<Data, Error>
    let timer: Task<Void, Never>
}
private func bytes<T: FixedWidthInteger>(_ v: T) -> Data { withUnsafeBytes(of: v.bigEndian) { Data($0) } }
private struct Frame: Sendable {
    let tag: UInt8
    let seq, lease: UInt64
    let payload: Data
    static func read(_ input: FileHandle, _ limit: Int) async throws -> Frame {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global().async {
                do {
                    let h = input.readData(ofLength: 21)
                    guard h.count == 21 else { throw PeerError.disconnected }
                    let len = Int(h.prefix(4).reduce(UInt32(0)) { ($0 << 8) + UInt32($1) })
                    try check((17...limit).contains(len))
                    func n(_ a: Int) -> UInt64 {
                        h[a..<(a+8)].reduce(UInt64(0)) { ($0 << 8) + UInt64($1) }
                    }
                    let data = input.readData(ofLength: len-17)
                    try check(data.count == len-17)
                    continuation.resume(returning: Frame(tag: h[4], seq: n(5), lease: n(13), payload: data))
                } catch { continuation.resume(throwing: error) }
            }
        }
    }
}

public actor AIOSBridge {
    private let id, peer, scope: String
    private let plugins: [String: Plugin]
    private let output: FileHandle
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
    private var used = 0
    private var closed = false

    public init(id: String, scope: String, peer: String, output: FileHandle, plugins: [String: Plugin]) throws {
        try check(valid(id) && valid(peer) && valid(scope) && id != peer)
        var known = Set<Address>()
        for (alias, p) in plugins {
            try check(valid(alias) && known.insert(p.provide.address).inserted)
            try p.provide.validate()
            for item in p.inject { try item.validate() }
        }
        self.id = id; self.scope = scope; self.peer = peer; self.output = output; self.plugins = plugins
    }
    public static func stdio(_ plugins: [String: Plugin]) async throws {
        let env = ProcessInfo.processInfo.environment
        let endpoint = try AIOSBridge(id: env["AIOS_BRIDGE_ID"] ?? "", scope: env["AIOS_BRIDGE_SCOPE"] ?? "",
            peer: env["AIOS_BRIDGE_PEER"] ?? "", output: .standardOutput, plugins: plugins)
        try await endpoint.serve(.standardInput)
    }

    private func write(_ tag: UInt8, _ seq: UInt64, _ body: Object? = nil, lease: UInt64 = 0) throws {
        guard !closed else { throw PeerError.disconnected }
        let payload = try body.map(encode) ?? Data()
        guard payload.count + 17 <= limit else { throw PeerError.overloaded }
        var data = bytes(UInt32(payload.count + 17))
        data.append(tag); data.append(bytes(seq)); data.append(bytes(lease)); data.append(payload)
        try output.write(contentsOf: data)
    }
    private func publish() throws {
        let services: [Object] = active.keys.sorted().compactMap { alias in
            guard let i = active[alias] else { return nil }
            let s = i.plugin.provide
            let key: Object = ["service": s.key, "major": s.major, "name": s.name as Any? ?? NSNull()]
            return ["key": key, "minor": s.minor, "methods": s.methods, "lease": i.lease, "path": [id]]
        }
        revision += 1
        try write(2, revision, ["plugins": plugins.keys.sorted(), "services": services, "topics": [String]()])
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
                    leases += 1
                    let i = try Instance(config, bindings, plugin, leases)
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
            try check(lease > 0 && seen.insert(lease).inserted && offers[address] == nil &&
                (lease > highest || available[address] == remote) && path.count <= 8 &&
                path.last == peer && !path.contains(id) && Set(path).count == path.count)
            offers[address] = remote
        }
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
    private func callback(_ parent: String, _ key: String, _ name: String?, _ method: String,
                          _ args: [Data]) async throws -> Data {
        try Task.checkCancellation()
        guard let caller = running[parent]?.instance, !closed, pending.count < 1024,
              let pos = caller.plugin.inject.firstIndex(where: {
                  $0.key == key && $0.name == name && $0.methods[method] == args.count
              }) else { throw PeerError.unavailable }
        let spec = caller.plugin.inject[pos]
        sent += 1
        let rid = "swift.\(sent)" + (parent == "swift.\(sent)" ? ".child" : "")
        let t = Ticket(seq: sent, lease: caller.leases[pos], version: spec.version)
        var body = base("request", rid, spec.version)
        body["key"] = key; body["method"] = method; body["name"] = name
        body["parentRequestId"] = parent
        switch args.count {
        case 0: body["payload"] = NSNull()
        case 1: body["payload"] = try parse(args[0])
        default: body["payload"] = try args.map(parse)
        }
        try write(5, t.seq, body, lease: t.lease)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let alarm = Task {
                    do { try await Task.sleep(for: .seconds(30)) } catch { return }
                    endCallback(rid)
                }
                pending[rid] = Pending(ticket: t, reply: continuation, timer: alarm)
            }
        } onCancel: {
            Task { await self.endCallback(rid) }
        }
    }
    private func result(_ rid: String, _ t: Ticket, _ value: Data?, _ code: String, _ started: Bool) throws {
        if closed { return }
        var body = base("response", rid, t.version)
        if let data = value, data.count + 512 < limit, let payload = try? parse(data) {
            body["status"] = "ok"; body["payload"] = payload
        } else {
            body["status"] = "error"
            let failure: Object = ["code": code, "message": code, "started": started,
                                   "stage": started ? "execution" : "admission"]
            body["error"] = failure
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
        let parts = version.split(separator: ".", omittingEmptySubsequences: false).compactMap { Int($0) }
        guard let i = active.values.first(where: { $0.lease == frame.lease }),
              let key = body["key"] as? String, key == i.plugin.provide.key,
              body["name"] as? String == i.plugin.provide.name, parts.count == 2,
              parts[0] == i.plugin.provide.major, (0...i.plugin.provide.minor).contains(parts[1]),
              let method = body["method"] as? String, let count = i.plugin.provide.methods[method],
              let payload = body["payload"], count != 0 || payload is NSNull,
              count < 2 || (payload as? [Any])?.count == count else {
            return try result(rid, t, nil, "revoked", false)
        }
        let charge = frame.payload.count + 17
        if used + charge > 8 << 20 || running.count >= 1024 {
            return try result(rid, t, nil, "queue_full", false)
        }
        let data = try encode(payload)
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        let ms = min(now+30000, body["deadline"] as? Int64 ?? now+30000)
        if ms <= now { return try result(rid, t, nil, "deadline", false) }
        let ctx = Ctx { key, name, method, args in
            try await self.callback(rid, key, name, method, args)
        }
        let handler = i.target
        used += charge
        i.calls += 1
        let work = Task { () -> Void in
            let alarm = Task {
                do { try await Task.sleep(for: .milliseconds(ms-now)) } catch { return }
                running[rid]?.work.cancel()
            }
            let value = Task.isCancelled ? nil : try? await handler.handle(ctx, method: method, payload: data)
            alarm.cancel()
            try? result(rid, t, value, "execution", true)
            running.removeValue(forKey: rid)?.instance.release()
            used -= charge
        }
        running[rid] = Job(ticket: t, instance: i, work: work)
    }
    private func accept(_ f: Frame) throws {
        try check((5...7).contains(f.tag) == (f.lease != 0))
        if epoch == 0 {
            let h = try object(f.payload)
            guard f.tag == 1, f.seq == 0, h["sender"] as? String == peer, h["recipient"] as? String == id,
                  h["protocol"] as? String == "aios-bridge/1", let v = h["epoch"] as? UInt64, v > 0,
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
        guard !closed, epoch == 0 else { throw PeerError.invalid }
        try write(1, 0, ["protocol": "aios-bridge/1", "sender": id, "recipient": peer,
                         "epoch": 1, "maxFrame": limit, "scope": scope])
        do {
            while !closed {
                let f = try await Frame.read(input, epoch == 0 ? 4096 : limit)
                try accept(f)
            }
        } catch {
            await shutdown()
            throw error
        }
        await shutdown()
    }
}
