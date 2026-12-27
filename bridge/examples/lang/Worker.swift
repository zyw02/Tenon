import Foundation

private struct Renderer: Handler {
    let color: String
    func handle(_ ctx: Ctx, method: String, payload: Data) async throws -> Data {
        if method == "pid" { return try JSONEncoder().encode(ProcessInfo.processInfo.processIdentifier) }
        let result = try await ctx.call("lookup", "label", [payload])
        let label = try JSONDecoder().decode(String.self, from: result)
        return try JSONEncoder().encode(color + "/" + label)
    }
}
@main struct Worker {
    static func main() async throws {
        let render = Plugin(provide: Service("render", methods: ["format": 1, "pid": 0]),
                            inject: [Service("lookup", methods: ["label": 1])]) { data in
            let color = try JSONDecoder().decode(String.self, from: data)
            guard ["blue", "green"].contains(color) else { throw PeerError.rejected }
            return Renderer(color: color)
        }
        #if BRIDGE_PACKET_TEST
        try await runAppChannel(["format": render])
        #else
        try await Bridge.stdio(["format": render])
        #endif
    }
}
