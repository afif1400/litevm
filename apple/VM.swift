import Foundation
import Virtualization
import Darwin

// The host and guest speak their own binary protocol. This bridge only owns VZ
// objects and copies bytes between each guest vsock and its host transport.
func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

let bootTracing = ProcessInfo.processInfo.environment["PROTOTYPE_BOOT_TRACE"] == "1"

func bootMark(_ name: String) {
    if bootTracing {
        let stamp = DispatchTime.now().uptimeNanoseconds
        FileHandle.standardError.write(Data(("BOOTMARK " + name + " " + String(stamp) + "\n").utf8))
    }
}

func pump(_ source: Int32, _ destination: Int32, guestOutput: Bool = false) {
    var awaitingGreeting = guestOutput && bootTracing
    var buffer = [UInt8](repeating: 0, count: 65536)
    while true {
        let n = read(source, &buffer, buffer.count)
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { return }
        if awaitingGreeting {
            bootMark("greeting")
            awaitingGreeting = false
        }
        let written = buffer.withUnsafeBytes { bytes in
            var pos = 0
            while pos < n {
                let count = write(destination, bytes.baseAddress! + pos, n - pos)
                if count < 0 && errno == EINTR { continue }
                if count <= 0 { return false }
                pos += count
            }
            return true
        }
        if !written { return }
    }
}

final class Listener: NSObject, VZVirtioSocketListenerDelegate {
    let input: Int32
    let output: Int32
    let ended: () -> Void
    init(input: Int32, output: Int32, ended: @escaping () -> Void) {
        self.input = input
        self.output = output
        self.ended = ended
    }
    var active: VZVirtioSocketConnection?
    func listener(_ listener: VZVirtioSocketListener, shouldAcceptNewConnection connection: VZVirtioSocketConnection, from socketDevice: VZVirtioSocketDevice) -> Bool {
        guard active == nil else { return false }
        bootMark("vsock")
        active = connection
        let fd = connection.fileDescriptor
        DispatchQueue.global().async { pump(self.input, fd); self.ended() }
        DispatchQueue.global().async { pump(fd, self.output, guestOutput: true); self.ended() }
        return true
    }
}

func configuration(_ args: [String]) throws -> VZVirtualMachineConfiguration {
    let boot = VZLinuxBootLoader(kernelURL: URL(fileURLWithPath: args[1]))
    boot.initialRamdiskURL = URL(fileURLWithPath: args[2])
    // Let Linux probe independent virtio PCI devices concurrently during boot.
    boot.commandLine = "console=hvc0 rdinit=/init panic=-1 quiet driver_async_probe=virtio-pci"
    let config = VZVirtualMachineConfiguration()
    if bootTracing { boot.commandLine += " prototype_boot_trace=1" }
    config.bootLoader = boot
    let cpuSetting = ProcessInfo.processInfo.environment["PROTOTYPE_CPUS"] ?? "2"
    guard let cpus = Int(cpuSetting), (1...2).contains(cpus) else { fail("expected 1 or 2 vCPUs") }
    config.cpuCount = cpus
    let memory = ProcessInfo.processInfo.environment["PROTOTYPE_MEMORY_MIB"] ?? "512"
    guard let mib = UInt64(memory), (256...4096).contains(mib) else { fail("invalid memory size") }
    config.memorySize = mib * 1024 * 1024
    if ProcessInfo.processInfo.environment["PROTOTYPE_MACHINE"] == "1" { boot.commandLine += " prototype.machine=1" }
    if args.count == 4 {
        let source = URL(fileURLWithPath: args[3], isDirectory: true)
        let device = VZVirtioFileSystemDeviceConfiguration(tag: "source")
        device.share = VZSingleDirectoryShare(directory: VZSharedDirectory(url: source, readOnly: true))
        config.directorySharingDevices = [device]
        boot.commandLine += " prototype.source=1"
    }
    if let disk = ProcessInfo.processInfo.environment["PROTOTYPE_SDK_DISK"] {
        let attachment = try VZDiskImageStorageDeviceAttachment(
            url: URL(fileURLWithPath: disk), readOnly: true)
        config.storageDevices = [VZVirtioBlockDeviceConfiguration(attachment: attachment)]
        boot.commandLine += " prototype.sdk=1"
        if ProcessInfo.processInfo.environment["PROTOTYPE_IMAGE_ROOT"] == "1" { boot.commandLine += " prototype.image_root=1" }
    }
    if let disk = ProcessInfo.processInfo.environment["PROTOTYPE_WORKSPACE_DISK"], !broker {
        let device = config.storageDevices.isEmpty ? "vda" : "vdb"
        let attachment = try VZDiskImageStorageDeviceAttachment(url: URL(fileURLWithPath: disk),
            readOnly: false, cachingMode: .automatic, synchronizationMode: .full)
        config.storageDevices.append(VZVirtioBlockDeviceConfiguration(attachment: attachment))
        boot.commandLine += " prototype.workspace=" + device
    }
    config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
    config.socketDevices = [VZVirtioSocketDeviceConfiguration()]
    let console = VZVirtioConsoleDeviceSerialPortConfiguration()
    console.attachment = VZFileHandleSerialPortAttachment(fileHandleForReading: nil, fileHandleForWriting: .standardError)
    config.serialPorts = [console]
    try config.validate()
    return config
}

// Each accepted socket owns a distinct VM. Only the host framework process
// and immutable SDK inputs are shared. VMs are allocated on request.
final class Guest {
    let vm: VZVirtualMachine
    let listener = VZVirtioSocketListener()
    let io: Listener
    var stopping = false
    init(config: VZVirtualMachineConfiguration, input: Int32, output: Int32, ended: @escaping () -> Void) {
        vm = VZVirtualMachine(configuration: config)
        io = Listener(input: input, output: output, ended: ended)
        listener.delegate = io
        (vm.socketDevices.first as! VZVirtioSocketDevice).setSocketListener(listener, forPort: 4000)
    }
    private var onFailure: (() -> Void)?
    func start(failed: @escaping () -> Void) {
        onFailure = failed
        bootMark("start_call")
        vm.start { result in
            bootMark("start_callback")
            if case let .failure(error) = result {
                FileHandle.standardError.write(Data(("VM start failed: \(error)\n").utf8))
                failed()
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 30) { [weak self] in
            if let self, self.io.active == nil { self.onFailure?() }
        }
    }
}

let broker = CommandLine.arguments.dropFirst().first == "--broker"
var args = CommandLine.arguments
if broker { args.remove(at: 1) }
guard [3,4].contains(args.count) else { fail("expected kernel and initramfs") }

if broker {
    signal(SIGPIPE, SIG_IGN)
    let parent = getppid()
    guard parent != 1 else { fail("pool owner exited") }
    let owner = DispatchSource.makeProcessSource(identifier: parent, eventMask: .exit, queue: .main)
    owner.setEventHandler { exit(0) }
    owner.resume()
    var guests = [Int32: Guest]()
    func accepted(_ fd: Int32) {
        let host = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        let finish = {
            DispatchQueue.main.async {
                guard let guest = guests[fd], !guest.stopping else { return }
                guest.stopping = true
                shutdown(host.fileDescriptor, SHUT_RDWR)
                if let conn = guest.io.active { shutdown(conn.fileDescriptor, SHUT_RDWR) }
                if guest.vm.canStop {
                    guest.vm.stop { _ in guests.removeValue(forKey: fd) }
                } else {
                    guests.removeValue(forKey: fd)
                }
            }
        }
        do {
            let guest = Guest(config: try configuration(args), input: fd, output: fd, ended: finish)
            guests[fd] = guest
            guest.start(failed: finish)
        } catch {
            FileHandle.standardError.write(Data(("VM configuration failed: \(error)\n").utf8))
        }
    }
    DispatchQueue.global().async {
        while true {
            let fd = accept(STDIN_FILENO, nil, nil)
            if fd < 0 && errno == EINTR { continue }
            if fd < 0 { fail("bridge listener closed") }
            _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
            DispatchQueue.main.async { accepted(fd) }
        }
    }
    withExtendedLifetime(owner) { dispatchMain() }
} else {
    bootMark("bridge_entry")
    let config = try configuration(args)
    bootMark("configured")
    let guest = Guest(config: config, input: STDIN_FILENO, output: STDOUT_FILENO) { exit(0) }
    guest.start { exit(1) }
    withExtendedLifetime(guest) { dispatchMain() }
}
