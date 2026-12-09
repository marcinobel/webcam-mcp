import AVFoundation
import CoreMedia
import CoreImage
import ImageIO
import Foundation

let args = CommandLine.arguments
let outPath = args.count > 1 ? args[1] : NSTemporaryDirectory() + "emmeet-4k-controlled.png"

guard let dev = AVCaptureDevice.DiscoverySession(
    deviceTypes: [.external, .builtInWideAngleCamera],
    mediaType: .video, position: .unspecified)
    .devices.first(where: { $0.localizedName.lowercased().contains("emeet") }) else {
    print("EMEET not found"); exit(1)
}
print("device: \(dev.localizedName)")

// configure device BEFORE the session exists
do {
    try dev.lockForConfiguration()
    for f in dev.formats {
        let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
        if dim.width == 3840 { dev.activeFormat = f }
    }
    if dev.isFocusModeSupported(.continuousAutoFocus) { dev.focusMode = .continuousAutoFocus }
    if dev.isExposureModeSupported(.continuousAutoExposure) { dev.exposureMode = .continuousAutoExposure }
    dev.unlockForConfiguration()
    let d0 = CMVideoFormatDescriptionGetDimensions(dev.activeFormat.formatDescription)
    print("pre-config: fmt=\(d0.width)x\(d0.height) focus=\(dev.focusMode.rawValue) exp=\(dev.exposureMode.rawValue)")
} catch { print("pre-config failed: \(error)"); exit(1) }

final class Grabber: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    let dev: AVCaptureDevice
    let outPath: String
    let lockAt: Date
    let grabAt: Date
    private var locked = false
    private var grabbed = false
    private var firstAt: Date?
    init(dev: AVCaptureDevice, outPath: String, lockAt: Date, grabAt: Date) {
        self.dev = dev; self.outPath = outPath; self.lockAt = lockAt; self.grabAt = grabAt
    }
    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        let now = Date()
        if firstAt == nil { firstAt = now; print("first buffer at \(now)") }
        if !locked && now >= lockAt {
            locked = true
            do {
                try dev.lockForConfiguration()
                if dev.isExposureModeSupported(.locked) { dev.exposureMode = .locked }
                dev.unlockForConfiguration()
            } catch { print("lock failed: \(error)") }
        }
        if !grabbed && now >= grabAt, let pb = CMSampleBufferGetImageBuffer(sampleBuffer) {
            grabbed = true
            let ci = CIImage(cvPixelBuffer: pb)
            let ctx = CIContext()
            guard let cg = ctx.createCGImage(ci, from: ci.extent) else { print("no cgimage"); exit(1) }
            let url = URL(fileURLWithPath: outPath) as CFURL
            guard let dest = CGImageDestinationCreateWithURL(url, "public.png" as CFString, 1, nil) else { print("no dest"); exit(1) }
            CGImageDestinationAddImage(dest, cg, nil)
            CGImageDestinationFinalize(dest)
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: outPath)
            print("saved \(cg.width)x\(cg.height) -> \(outPath) focus=\(dev.focusMode.rawValue) exp=\(dev.exposureMode.rawValue)")
            exit(0)
        }
    }
}

let session = AVCaptureSession()
session.beginConfiguration()
guard let input = try? AVCaptureDeviceInput(device: dev) else { print("input failed"); exit(1) }
session.addInput(input)
let out = AVCaptureVideoDataOutput()
out.alwaysDiscardsLateVideoFrames = true
let t0 = Date()
out.setSampleBufferDelegate(
    Grabber(dev: dev, outPath: outPath, lockAt: t0.addingTimeInterval(3.0), grabAt: t0.addingTimeInterval(4.5)),
    queue: DispatchQueue(label: "cam.grab"))
session.addOutput(out)
session.commitConfiguration()
session.startRunning()
DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
    let d1 = CMVideoFormatDescriptionGetDimensions(dev.activeFormat.formatDescription)
    print("isRunning=\(session.isRunning) activeFmt=\(d1.width)x\(d1.height)")
}
DispatchQueue.global().asyncAfter(deadline: .now() + 20) { print("timeout: no frame"); exit(2) }
RunLoop.main.run()