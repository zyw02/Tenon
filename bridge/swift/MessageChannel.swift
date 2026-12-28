import Foundation

/// One authenticated, reliable duplex link. The application checks the remote
/// identity before returning it. Deliver packets in order with no duplication.
/// A sender may suspend under backpressure. Receiving must remain independent.
/// close() must interrupt pending sends and receives, even on cancellation.
public protocol BridgeMessageChannel: Sendable {
    /// Maximum packet size negotiated by the application, in bytes.
    var maxMessage: Int { get }
    func send(_ packet: Data) async throws
    func receive() async throws -> Data?
    func close()
}

// The adapter holds only one partial frame and the unused tail of the last
// packet. It accepts both multiple frames per packet and split frame headers.
private actor PacketInput {
    let link: any BridgeMessageChannel
    let bound: Int
    var buffered = Data()

    init(_ link: any BridgeMessageChannel, bound: Int) {
        self.link = link
        self.bound = bound
    }

    func read(_ limit: Int) async throws -> Frame {
        var needed = 4
        while true {
            if buffered.count >= 4 {
                needed = try Frame.length(buffered, limit: limit)
                if buffered.count >= needed { break }
            }
            guard let packet = try await link.receive() else { throw PeerError.disconnected }
            try Task.checkCancellation()
            guard !packet.isEmpty, packet.count <= bound else { throw PeerError.invalid }
            buffered.append(packet)
        }
        let frame = try Frame.decode(buffered.prefix(21), Data(buffered.prefix(needed).dropFirst(21)))
        buffered.removeFirst(needed)
        return frame
    }
}

// A short critical section owns the close flag and byte reservation only.
// Never call application code or resume a continuation while holding the lock.
private final class PacketOutput: @unchecked Sendable {
    let link: any BridgeMessageChannel
    let stream: AsyncStream<Data>
    let writer: AsyncStream<Data>.Continuation
    private let lock = NSLock()
    private var held = 0
    private var closed = false

    init(_ link: any BridgeMessageChannel) {
        self.link = link
        (stream, writer) = AsyncStream<Data>.makeStream(bufferingPolicy: .bufferingOldest(1024))
    }

    func write(_ frame: Data) throws {
        let accepted = lock.withLock {
            if closed || frame.count > (8 << 20) - held { return false }
            held += frame.count
            return true
        }
        guard accepted, case .enqueued = writer.yield(frame) else {
            // Losing any frame would break the session's ordering contract.
            close()
            throw PeerError.overloaded
        }
    }

    func pump(bound: Int) async throws {
        do {
            for await frame in stream {
                var offset = frame.startIndex
                while offset < frame.endIndex {
                    try Task.checkCancellation()
                    let next = min(offset + bound, frame.endIndex)
                    try await link.send(Data(frame[offset..<next]))
                    offset = next
                }
                lock.withLock { held -= frame.count }
            }
        } catch {
            close()
            throw error
        }
    }

    func close() {
        let notify = lock.withLock {
            if closed { return false }
            closed = true
            return true
        }
        if notify {
            writer.finish()
            link.close()
        }
    }
}

public extension Bridge {
    /// Request one connection from the application's transport. A cancelled
    /// open is never mounted, even if the transport returns a channel late.
    /// For a reconnect, call again with a fresh connection. No plugin or
    /// request from the previous connection is carried across.
    static func serve(id: String, scope: String, peer: String, plugins: [String: Plugin],
                      connect: @Sendable () async throws -> any BridgeMessageChannel) async throws {
        try Task.checkCancellation()
        let link = try await connect()
        let output = PacketOutput(link)
        defer { output.close() }
        try Task.checkCancellation()
        let bound = min(link.maxMessage, 16 * 1024)
        guard bound > 0 else { throw PeerError.invalid }
        let input = PacketInput(link, bound: bound)
        let endpoint = try Bridge(id: id, scope: scope, peer: peer, write: output.write, plugins: plugins)
        try await withTaskCancellationHandler {
            try await withThrowingTaskGroup(of: Void.self) { group in
                group.addTask { try await output.pump(bound: bound) }
                do {
                    try await endpoint.readLoop { try await input.read($0) }
                    output.writer.finish()
                    try await group.waitForAll()
                    try Task.checkCancellation()
                } catch {
                    output.close()
                    group.cancelAll()
                    try Task.checkCancellation()
                    throw error
                }
            }
        } onCancel: {
            output.close()
        }
    }
}
