import Foundation

private let noticeEvent = Event("python/notice", .emit)
private let fan = Event("python/fan", .parallel)
private let decision = Event("python/decision", .serial)
private let guardEvent = Event("python/guard", .bail)
private let policy = Event("python/policy", .waterfall)
private let audit = Event("python/audit", .emit)
private let undeclared = Event("python/ungranted", .emit)
private let events = [noticeEvent, fan, decision, guardEvent, policy]

private func json(_ value: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: value, options: .fragmentsAllowed)
}
private func string(_ payload: Data) throws -> String {
    guard let value = try JSONSerialization.jsonObject(with: payload, options: .fragmentsAllowed) as? String else {
        throw PeerError.invalid
    }
    return value
}
private func expect(_ value: Bool, _ description: String) throws {
    if !value { throw FixtureFailure(description: description) }
}
private struct FixtureFailure: Error { let description: String }

private final class Observations: @unchecked Sendable {
    private let lock = NSLock()
    private var notices = [String]()
    private var fans = 0
    func record(_ message: String) { lock.withLock { notices.append(message) } }
    func markFan() { lock.withLock { fans += 1 } }
    func take() -> [String] {
        lock.withLock {
            defer { notices.removeAll() }
            return notices
        }
    }
    func result() throws -> Data { try lock.withLock { try json([notices, fans]) } }
}
private let audits = Observations()

private struct Audit: EventListener {
    let color: String
    func notice(_ topic: Event, payload: Data) throws {
        try expect(try string(payload) == color, "event-only plugin received the selected color")
        audits.record(color)
    }
}

private actor Terminal {
    private(set) var hits = 0
    func call() throws -> Data {
        hits += 1
        return try json("terminal")
    }
}

private final class Fixture: EventListener {
    let color: String
    let observed = Observations()
    init(_ config: Data) throws {
        let color = try string(config)
        try expect(["blue", "green"].contains(color), "known fixture color")
        self.color = color
    }
    func notice(_ topic: Event, payload: Data) throws {
        observed.record(try string(payload))
    }
    func parallel(_ ctx: Ctx, _ topic: Event, payload: Data) async throws {
        try expect(try string(payload) == "rust", "Rust parallel event")
        await Task.yield()
        observed.markFan()
    }
    func serial(_ ctx: Ctx, _ topic: Event, payload: Data) async throws -> EventDecision {
        switch try string(payload) {
        case "rust-null": .stop(try json(NSNull()))
        case "rust-false": .stop(try json(false))
        default: .proceed
        }
    }
    func bail(_ topic: Event, payload: Data) throws -> EventDecision {
        try string(payload) == "rust-stop" ? .stop(json(0)) : .proceed
    }
    func waterfall(_ ctx: Ctx, _ topic: Event, payload: Data, next: @escaping EventNext) async throws -> Data {
        if try string(payload) == "rust-veto" { return try json("python-veto") }
        let result = try await string(next())
        do {
            _ = try await next()
            throw FixtureFailure(description: "the same continuation ran twice")
        } catch PeerError.rejected {}
        return try json("\(color)(\(result))")
    }
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data {
        try expect(method == "verify", "fixture service method")
        try expect(audits.take() == [color], "event-only lifecycle observed")
        try expect(try await ctx.serial(decision, json("python-null")) == .stop(json(NSNull())), "null stop")
        try expect(try await ctx.serial(decision, json("python-false")) == .stop(json(false)), "false stop")
        try expect(try await ctx.serial(decision, json("python-pass")) == .proceed, "serial continues")
        try expect(try await ctx.bail(guardEvent, json("python-stop")) == .stop(json(0)), "zero stop")
        try expect(try await ctx.bail(guardEvent, json("python-pass")) == .proceed, "bail continues")
        for index in 0..<3 {
            try await ctx.emit(noticeEvent, json("python-\(index)"))
        }
        try await ctx.parallel(fan, json("python"))
        let terminal = Terminal()
        let veto = try await ctx.waterfall(policy, json("python-veto")) { try await terminal.call() }
        try expect(try string(veto) == "rust-veto", "Rust veto result")
        try expect(await terminal.hits == 0, "veto skips terminal")
        let result = try await ctx.waterfall(policy, json("python-go")) { try await terminal.call() }
        try expect(try string(result) == "rust(terminal)", "waterfall result")
        try expect(await terminal.hits == 1, "terminal runs once")
        do {
            try await ctx.emit(undeclared, json(""))
            throw FixtureFailure(description: "an undeclared event was sent")
        } catch PeerError.rejected {}
        return try observed.result()
    }
}

@main
private struct SwiftEvents {
    static func main() async throws {
        try await Bridge.stdio([
            "audit": Plugin(receiveEvents: [audit]) { try Audit(color: string($0)) },
            "fixture": Plugin(provide: Service("python.check", methods: ["verify": 0]),
                              sendEvents: events, receiveEvents: events) { try Fixture($0) },
        ])
    }
}
