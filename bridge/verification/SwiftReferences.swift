import Foundation

private let handles = Service("test.handles", methods: ["callback": 1, "object": 0, "deferred": 0, "revoke": 1])

private actor Counter {
    var value = 0
    func run(_ op: ObjectOperation) throws -> Data {
        switch op {
        case .get("n"): break
        case .method("add", let payload):
            guard let args = try parse(payload) as? [Int], args.count == 1 else { throw PeerError.invalid }
            let (sum, overflow) = value.addingReportingOverflow(args[0])
            guard !overflow else { throw PeerError.invalid }
            value = sum
        default: throw PeerError.rejected
        }
        return try encode(value)
    }
}

private struct Origin: Handler {
    let publisher: ReferencePublisher
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data {
        switch method {
        case "callback":
            return try publisher.function { _, args in try encode([parse(payload), parse(args)]) }
        case "object":
            let counter = Counter()
            return try publisher.object { _, op in try await counter.run(op) }
        case "deferred":
            return try publisher.future(.seconds(5)) {
                try await Task.sleep(for: .milliseconds(25))
                return try encode(42)
            }
        case "revoke":
            try publisher.revoke(payload)
            return try encode(NSNull())
        default: throw PeerError.rejected
        }
    }
}

private func expect(_ data: Data, _ value: Any) throws {
    guard data == (try encode(value)) else { throw PeerError.invalid }
}
private func rejected(_ run: () async throws -> Data) async throws {
    do { _ = try await run() }
    catch PeerError.rejected { return }
    throw PeerError.invalid
}

private struct Reader: Handler {
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data {
        guard method == "verify" else { throw PeerError.invalid }
        let callback = try await RemoteReference(ctx, handle: ctx.call(handles.key, "callback", [encode("blue")]))
        try await expect(callback.call(encode([4, "text"])), ["blue", [4, "text"]])
        let other = try await callback.retain()
        try await callback.release()
        try await rejected { try await callback.call(encode([1])) }
        try await expect(other.call(encode([2])), ["blue", [2]])
        try await other.release()

        let counter = try await RemoteReference(ctx, handle: ctx.call(handles.key, "object", []))
        try await expect(counter.get("n"), 0)
        try await expect(counter.method("add", encode([7])), 7)
        try await expect(counter.get("n"), 7)
        try await rejected { try await counter.method("denied", encode([])) }
        try await counter.release()
        try await rejected { try await counter.get("n") }

        let future = try await RemoteReference(ctx, handle: ctx.call(handles.key, "deferred", []))
        let copy = try await future.retain()
        async let first = future.wait()
        async let second = copy.wait()
        try await expect(first, 42)
        try await expect(second, 42)
        try await future.release()
        try await expect(copy.wait(), 42)
        try await copy.release()
        return try encode(true)
    }
}

@main
private struct SwiftReferences {
    static func main() async throws {
        let plugin: Plugin
        switch CommandLine.arguments.last {
        case "reader":
            plugin = Plugin(provide: Service("test.check", methods: ["verify": 0]),
                            inject: [handles, RemoteReference.dependency]) { _ in Reader() }
        case "origin":
            plugin = .publishingReferences(provide: handles, capacity: 4, timeout: .seconds(5)) {
                _, publisher in Origin(publisher: publisher)
            }
        default: throw PeerError.invalid
        }
        try await Bridge.stdio(["probe": plugin])
    }
}
