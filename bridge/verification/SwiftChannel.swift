import Foundation
#if canImport(Glibc)
import Glibc
#else
import Darwin
#endif

// One ordered application channel. Use very small packets to split every
// header. A test controller owns the endpoint through its inherited pipes.
private final class AppLink: BridgeMessageChannel, @unchecked Sendable {
    let maxMessage = 13
    private let lock = NSLock()
    private var closed = false
    func receive() async throws -> Data? {
        try await withCheckedThrowingContinuation { result in
            DispatchQueue.global().async {
                // FileHandle.read(upToCount:) may wait for the entire
                // buffer on a Linux pipe. One read gives one fragment here.
                var bytes = [UInt8](repeating: 0, count: self.maxMessage)
                while true {
                    let n = read(STDIN_FILENO, &bytes, self.maxMessage)
                    if n < 0 && errno == EINTR { continue }
                    if n < 0 { result.resume(throwing: PeerError.disconnected) }
                    else { result.resume(returning: n > 0 ? Data(bytes.prefix(n)) : nil) }
                    break
                }
            }
        }
    }
    func send(_ packet: Data) async throws {
        precondition(!packet.isEmpty && packet.count <= maxMessage)
        try FileHandle.standardOutput.write(contentsOf: packet)
    }
    func close() {
        lock.withLock {
            precondition(!closed)
            closed = true
        }
        try? FileHandle.standardInput.close()
    }
}

// A paused application can cancel an open before it finishes, or while the
// first packet is flow controlled. Neither operation may leave a live endpoint.
private final class PausedLink: BridgeMessageChannel, @unchecked Sendable {
    let maxMessage: Int
    let (open, didOpen) = AsyncStream<Void>.makeStream()
    let (sendStarted, didSend) = AsyncStream<Void>.makeStream()
    let (blocked, unblock) = AsyncStream<Void>.makeStream()
    let (received, input) = AsyncStream<Data>.makeStream()
    private let lock = NSLock()
    private var closeCount = 0
    private var sends = 0
    init(_ limit: Int = 31) { maxMessage = limit }

    func receive() async throws -> Data? {
        var reader = received.makeAsyncIterator()
        return await reader.next()
    }

    func send(_ packet: Data) async throws {
        lock.withLock { sends += 1 }
        didSend.yield()
        for await _ in blocked {}
        throw PeerError.disconnected
    }

    func close() {
        lock.withLock { closeCount += 1 }
        input.finish()
        unblock.finish()
    }

    func check(_ count: Int) {
        lock.withLock {
            precondition(closeCount == 1 && sends == count)
        }
    }
}

private actor DelayedOpen {
    var resume: CheckedContinuation<Void, Never>?
    func start(_ link: PausedLink) async -> PausedLink {
        await withCheckedContinuation {
            resume = $0
            link.didOpen.yield()
        }
        return link
    }
    func finish() { resume!.resume() }
}

private func checkCancellation() async throws {
    let late = PausedLink()
    let gate = DelayedOpen()
    let opening = Task {
        try await Bridge.serve(id: "one", scope: "app", peer: "two", plugins: [:]) {
            await gate.start(late)
        }
    }
    for await _ in late.open { break }
    opening.cancel()
    await gate.finish()
    do { try await opening.value; preconditionFailure("accepted late open") }
    catch is CancellationError {}
    late.check(0)

    let link = PausedLink()
    let active = Task {
        try await Bridge.serve(id: "one", scope: "app", peer: "two", plugins: [:]) { link }
    }
    for await _ in link.sendStarted { break }
    active.cancel()
    do { try await active.value; preconditionFailure("accepted cancelled link") }
    catch is CancellationError {}
    link.check(1)

    let invalid = PausedLink(0)
    do {
        try await Bridge.serve(id: "one", scope: "app", peer: "two", plugins: [:]) { invalid }
        preconditionFailure("accepted zero packet size")
    } catch PeerError.invalid {}
    invalid.check(0)
}

func runAppChannel(_ plugins: [String: Plugin]) async throws {
    if CommandLine.arguments.dropFirst().first == "--self-test" {
        try await checkCancellation()
        print("PASS Swift cancellation during open and send, invalid size, exactly one close")
        return
    }
    let env = ProcessInfo.processInfo.environment
    try await Bridge.serve(id: env["BRIDGE_ID"] ?? "", scope: env["BRIDGE_SCOPE"] ?? "",
                           peer: env["BRIDGE_PEER"] ?? "", plugins: plugins) { AppLink() }
}
