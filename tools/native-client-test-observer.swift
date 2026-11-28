// Read timestamp strips ONLY from the identified test process/window. No pixels
// are written to disk. The capture permission check never prompts the user.
import AppKit
import CoreGraphics
import CoreMedia
import CoreVideo
import Darwin
import Foundation
import ScreenCaptureKit

struct ProbeError: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

struct Samples: Encodable {
    var ageMs: [Double] = []
    var longestGapMs = 0.0
    var gapsOver50Ms = 0
    var trailingGapMs = 0.0
}

final class Observer: NSObject, SCStreamOutput {
    var samples = Samples()
    private var previousTime: UInt64?
    var lastMarker: Int?
    var received = 0, images = 0, sentinels = 0, markers = 0
    var candidateAge = 0.0

    private func recordGap(until time: UInt64) -> Double {
        guard let previous = previousTime, time > previous else { return 0 }
        var scale = mach_timebase_info_data_t()
        mach_timebase_info(&scale)
        let gap = Double(time - previous) * Double(scale.numer) / Double(scale.denom) / 1e6
        samples.longestGapMs = max(samples.longestGapMs, gap)
        if gap > 50 { samples.gapsOver50Ms += 1 }
        return gap
    }

    func finish(at end: UInt64) -> Samples {
        // A freeze can last until observation stops, with no next marker.
        samples.trailingGapMs = recordGap(until: end)
        return samples
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        received += 1
        guard type == .screen,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let info = attachments.first, info[.status] as? Int == SCFrameStatus.complete.rawValue,
              let displayTime = info[.displayTime] as? UInt64,
              let image = sample.imageBuffer else { return }
        let now = mach_absolute_time()
        var scale = mach_timebase_info_data_t()
        mach_timebase_info(&scale)
        guard now >= displayTime else { return }
        let captureOverhead = Double(now - displayTime) * Double(scale.numer) / Double(scale.denom) / 1e6
        let wallMs = Date().timeIntervalSince1970 * 1000 - captureOverhead
        CVPixelBufferLockBaseAddress(image, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(image, .readOnly) }
        guard let pixels = CVPixelBufferGetBaseAddress(image)?.assumingMemoryBound(to: UInt8.self) else { return }
        images += 1
        let width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image)
        let stride = CVPixelBufferGetBytesPerRow(image)
        // The source writes a magenta sentinel, 16 high-contrast timestamp
        // bits, and a cyan sentinel across the centre of the generated scene.
        for y in Swift.stride(from: height / 12, to: height * 11 / 12, by: 9) {
            let row = pixels.advanced(by: stride * y)
            var first: Int?, last: Int?
            for x in 0..<width {
                let p = row.advanced(by: x * 4)
                if first == nil && min(Int(p[0]), Int(p[2])) - Int(p[1]) > 75 { first = x }
                if first != nil && min(Int(p[0]), Int(p[1])) - Int(p[2]) > 75 { last = x }
            }
            guard let a = first, let b = last, b - a >= 90 else { continue }
            sentinels += 1
            var marker = 0, valid = true
            for bit in 0..<16 {
                let x = a + Int((Double(bit) + 1.5) * Double(b + 1 - a) / 18.0)
                let p = row.advanced(by: x * 4)
                let luma = (Int(p[0]) + Int(p[1]) + Int(p[2])) / 3
                if luma > 175 { marker |= 1 << bit }
                else if luma > 85 { valid = false; break }
            }
            guard valid else { continue }
            let age = Double((Int(wallMs) - marker) & 65535) + wallMs.truncatingRemainder(dividingBy: 1)
            markers += 1
            candidateAge = age
            guard age < 5000 else { continue }
            if marker != lastMarker {
                lastMarker = marker
                samples.ageMs.append(age)
                _ = recordGap(until: displayTime)
                previousTime = displayTime
            }
            return
        }
    }
}

@main
struct Main {
    @MainActor static func main() async {
        do { try await observe() }
        catch {
            FileHandle.standardError.write(Data("\(error)\n".utf8))
            exit(1)
        }
    }

    @MainActor static func observe() async throws {
        _ = NSApplication.shared
        guard CommandLine.arguments.count == 4, let pid = pid_t(CommandLine.arguments[1]),
              let seconds = UInt64(CommandLine.arguments[3]), (2...120).contains(seconds) else {
            throw ProbeError("Expected PID, test window title prefix and seconds")
        }
        guard CGPreflightScreenCaptureAccess() else {
            throw ProbeError("Test observer has no existing Screen Recording grant")
        }
        let title = CommandLine.arguments[2]
        let available = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        let matching = available.windows.filter {
            $0.owningApplication?.processID == pid && $0.title?.hasPrefix(title) == true && $0.windowLayer == 0
        }
        guard matching.count == 1, let window = matching.first else {
            let ours = available.windows.filter { $0.owningApplication?.processID == pid }.compactMap(\.title)
            throw ProbeError("No unique fixture window for test PID; its titles: \(ours)")
        }
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let config = SCStreamConfiguration()
        config.width = 480
        config.height = max(160, Int(480 * window.frame.height / window.frame.width))
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.minimumFrameInterval = CMTime(value: 1, timescale: 60)
        config.queueDepth = 3
        config.showsCursor = false
        let observer = Observer()
        let queue = DispatchQueue(label: "nuvion-fixture-pixels")
        let stream = SCStream(filter: filter, configuration: config, delegate: nil)
        try stream.addStreamOutput(observer, type: .screen, sampleHandlerQueue: queue)
        try await stream.startCapture()
        try await Task.sleep(nanoseconds: seconds * 1_000_000_000)
        let end = mach_absolute_time()
        try await stream.stopCapture()
        let stamps = queue.sync { observer.finish(at: end) }
        guard stamps.ageMs.count >= 10 else { throw ProbeError("Synthetic timestamp missing from test window: callbacks \(observer.received), complete images \(observer.images), sentinel pairs \(observer.sentinels), markers \(observer.markers), last candidate age \(observer.candidateAge)") }
        print(String(decoding: try JSONEncoder().encode(stamps), as: UTF8.self))
    }
}
