// Synthetic moving window for the native loopback test. Its marker embeds wall-clock milliseconds.
import AppKit

// Precompute detailed frames so a repeatable high-bitrate source only blits during capture.
func motionFrames() -> [CGImage] {
    let width = 960, height = 540
    var seed: UInt64 = 19
    return (0..<16).map { _ in
        var data = Data(count: width * height)
        data.withUnsafeMutableBytes { (pixels: UnsafeMutableRawBufferPointer) in
            for i in pixels.indices {
                seed = seed &* 6364136223846793005 &+ 1
                pixels[i] = UInt8(truncatingIfNeeded: seed >> 48)
            }
        }
        return CGImage(width: width, height: height, bitsPerComponent: 8, bitsPerPixel: 8,
                       bytesPerRow: width, space: CGColorSpaceCreateDeviceGray(), bitmapInfo: [],
                       provider: CGDataProvider(data: data as CFData)!, decode: nil,
                       shouldInterpolate: true, intent: .defaultIntent)!
    }
}

final class Scene: NSView {
    private let frames: [CGImage]
    private var frameIndex = 0

    init(frames: [CGImage]) {
        self.frames = frames
        super.init(frame: .zero)
    }
    required init?(coder: NSCoder) { return nil }

    override func draw(_ dirtyRect: NSRect) {
        if !frames.isEmpty {
            NSGraphicsContext.current!.cgContext.draw(frames[frameIndex], in: bounds)
            frameIndex = (frameIndex + 1) % frames.count
            return
        }
        let tick = Int(Date().timeIntervalSince1970 * 1000)
        NSColor(calibratedWhite: 0.22, alpha: 1).setFill()
        bounds.fill()
        NSColor.white.setFill()
        NSRect(x: CGFloat(tick / 3 % Int(bounds.width)), y: 0, width: 16, height: bounds.height).fill()
        let width = floor(bounds.width / 24)
        for column in 0..<18 {
            let colour: NSColor
            if column == 0 { colour = .magenta }
            else if column == 17 { colour = .cyan }
            else { colour = tick & (1 << (column - 1)) == 0 ? .black : .white }
            colour.setFill()
            NSRect(x: (bounds.width - 18 * width) / 2 + CGFloat(column) * width,
                   y: bounds.midY - 23, width: width, height: 46).fill()
        }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let motion = CommandLine.arguments.count == 3 && CommandLine.arguments[2] == "--motion"
guard CommandLine.arguments.count == 2 || motion else { exit(2) }
let window = NSWindow(contentRect: NSRect(x: 32, y: 40, width: 960, height: 540),
                      styleMask: [.titled], backing: .buffered, defer: false)
window.setFrame(NSRect(x: 32, y: 40, width: 960, height: 540), display: true)
window.title = CommandLine.arguments[1]
window.isReleasedWhenClosed = false
let scene = Scene(frames: motion ? motionFrames() : [])
window.contentView = scene
window.orderFrontRegardless()
let timer = Timer(timeInterval: 1.0 / 60, repeats: true) { _ in scene.needsDisplay = true }
RunLoop.main.add(timer, forMode: .common)
app.run()
