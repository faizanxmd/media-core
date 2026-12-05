import Darwin
import Foundation

/// A server found on the home network.
struct FoundServer: Identifiable, Hashable {
    var name: String
    /// The address it answered from first, then the ones it lists (`lan`).
    var addresses: [String]
    var version: String?
    var id: String { addresses.first ?? name }
}

/// Finds core-engine the way the TV and phone do (player/server/src/discover.rs): the UDP
/// message `media-core?` broadcast to port 8790 on every IPv4 network, answered with the same
/// JSON as `/api/v1/hello`.
enum Discovery {
    static let port: UInt16 = 8790
    static let probe = Array("media-core?".utf8)

    /// Asks for about `seconds` and returns every server that answered.
    static func run(seconds: Double = 1.5) async -> [FoundServer] {
        await withCheckedContinuation { cont in
            DispatchQueue.global(qos: .userInitiated).async {
                cont.resume(returning: scan(seconds: seconds))
            }
        }
    }

    /// The broadcast address of each IPv4 network that has one, and the all-ones address.
    private static func broadcastAddresses() -> [in_addr_t] {
        var out: [in_addr_t] = [in_addr_t(0xffff_ffff)]
        var ifs: UnsafeMutablePointer<ifaddrs>?
        guard getifaddrs(&ifs) == 0, let first = ifs else { return out }
        defer { freeifaddrs(ifs) }
        var p: UnsafeMutablePointer<ifaddrs>? = first
        while let i = p {
            defer { p = i.pointee.ifa_next }
            let flags = Int32(i.pointee.ifa_flags)
            guard flags & IFF_UP != 0, flags & IFF_LOOPBACK == 0, flags & IFF_BROADCAST != 0,
                  let a = i.pointee.ifa_addr, a.pointee.sa_family == UInt8(AF_INET),
                  let b = i.pointee.ifa_dstaddr else { continue }
            let addr = b.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { $0.pointee.sin_addr.s_addr }
            if !out.contains(addr) { out.append(addr) }
        }
        return out
    }

    private static func scan(seconds: Double) -> [FoundServer] {
        let fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP)
        guard fd >= 0 else { return [] }
        defer { close(fd) }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &on, socklen_t(MemoryLayout<Int32>.size))
        var tv = timeval(tv_sec: 0, tv_usec: 250_000)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        func probeOnce(to ip: in_addr_t) {
            var to = sockaddr_in()
            to.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
            to.sin_family = sa_family_t(AF_INET)
            to.sin_port = port.bigEndian
            to.sin_addr = in_addr(s_addr: ip)
            _ = withUnsafePointer(to: &to) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    sendto(fd, probe, probe.count, 0, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                }
            }
        }

        let targets = broadcastAddresses()
        // Twice: UDP may drop one.
        for _ in 0..<2 { targets.forEach(probeOnce) }

        var found: [String: FoundServer] = [:]
        let cap = 4096
        var buf = [UInt8](repeating: 0, count: cap)
        let end = Date().addingTimeInterval(seconds)
        while Date() < end {
            var from = sockaddr_in()
            var len = socklen_t(MemoryLayout<sockaddr_in>.size)
            let n = withUnsafeMutablePointer(to: &from) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    recvfrom(fd, &buf, cap, 0, $0, &len)
                }
            }
            guard n > 0 else { continue }
            guard let hello = try? JSONDecoder().decode(Hello.self, from: Data(buf[0..<n])) else { continue }
            var ipBuf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
            var sin = from.sin_addr
            inet_ntop(AF_INET, &sin, &ipBuf, socklen_t(INET_ADDRSTRLEN))
            let ip = String(cString: ipBuf)
            var addrs = ["http://\(ip):\(port)"]
            for a in hello.lan ?? [] where a.hasPrefix("http") {
                let t = a.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
                if !addrs.contains(t) { addrs.append(t) }
            }
            let name = hello.name ?? ip
            if var f = found[name] {
                for a in addrs where !f.addresses.contains(a) { f.addresses.append(a) }
                found[name] = f
            } else {
                found[name] = FoundServer(name: name, addresses: addrs, version: hello.version)
            }
        }
        return found.values.sorted { $0.name < $1.name }
    }
}
