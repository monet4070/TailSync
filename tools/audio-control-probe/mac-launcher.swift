// Launch the diagnostic host as a real .app so macOS attributes capture permission to this probe.
// A private Unix socket carries JSON control/status only; audio never enters this launcher.
import Foundation
import Darwin
import AppKit

let arguments = Array(CommandLine.arguments.dropFirst())
guard (5...6).contains(arguments.count) else { fatalError("socket-path local-ip remote-ip send|receive|check seconds [lan|tailscale|iroh]") }
let socketPath = arguments[0]
let server = socket(AF_UNIX, SOCK_STREAM, 0)
guard server >= 0 else { fatalError("socket") }
var address = sockaddr_un(); address.sun_family = sa_family_t(AF_UNIX)
let bytes = Array(socketPath.utf8) + [0]
guard bytes.count < MemoryLayout.size(ofValue: address.sun_path) else { fatalError("socket path") }
withUnsafeMutableBytes(of: &address.sun_path) { destination in bytes.withUnsafeBytes { destination.copyBytes(from: $0) } }
unlink(socketPath)
let bound = withUnsafePointer(to: &address) { pointer in pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(server, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) } }
guard bound == 0, chmod(socketPath, 0o600) == 0, listen(server, 1) == 0 else { fatalError("private socket") }
defer { close(server); unlink(socketPath) }
let descriptor = accept(server, nil, nil)
guard descriptor >= 0 else { fatalError("accept") }
var noSignal: Int32 = 1
setsockopt(descriptor, SOL_SOCKET, SO_NOSIGPIPE, &noSignal, socklen_t(MemoryLayout<Int32>.size))
let connection = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
let process = Process(), input = Pipe(), output = Pipe()
process.executableURL = Bundle.main.bundleURL.appendingPathComponent("Contents/MacOS/tailsync-audio-control-probe")
process.arguments = Array(arguments.dropFirst())
process.standardInput = input; process.standardOutput = output
process.standardError = FileHandle.standardError
output.fileHandleForReading.readabilityHandler = { handle in
    let data = handle.availableData
    if !data.isEmpty { try? connection.write(contentsOf: data) }
}
let application = NSApplication.shared
application.setActivationPolicy(.accessory)
let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 380, height: 110), styleMask: [.titled, .closable], backing: .buffered, defer: false)
window.title = "TailSync Audio Probe"
let label = NSTextField(wrappingLabelWithString: "正在检测连接或验证声音接力。\n仅在明确接受声音请求后才采集音频。")
label.frame = NSRect(x: 18, y: 20, width: 344, height: 65)
window.contentView?.addSubview(label)
process.terminationHandler = { _ in DispatchQueue.main.async { application.terminate(nil) } }
try process.run()
window.center(); window.makeKeyAndOrderFront(nil)
application.activate(ignoringOtherApps: true)
DispatchQueue.global().async {
    while true {
        let data = connection.availableData
        if data.isEmpty { try? input.fileHandleForWriting.close(); break }
        try? input.fileHandleForWriting.write(contentsOf: data)
    }
}
application.run()
process.waitUntilExit()
output.fileHandleForReading.readabilityHandler = nil
exit(process.terminationStatus)
