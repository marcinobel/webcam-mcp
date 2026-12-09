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
            print("saved \(cg.width)x\(cg.height) -> \(outPath)")
            print("at capture: focusMode=\(dev.focusMode.rawValue) exposureMode=\(dev.exposureMode.rawValue)")
            exit(0)
        }
    }
}

let session = AVCaptureSession()
session.beginConfiguration()
guard let input = try? AVCaptureDeviceInput(device: dev) else { print("input failed"); exit(1) }
session.addInput(input)
do {
    try dev.lockForConfiguration()
    for f in dev.formats {
        let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
        if dim.width == 3840 { dev.activeFormat = f; print("activeFormat: 4K") }
    }
    dev.unlockForConfiguration()
} catch { print("format lock failed: \(error)") }
let out = AVCaptureVideoDataOutput()
out.alwaysDiscardsLateVideoFrames = true
let t0 = Date()
out.setSampleBufferDelegate(
    Grabber(dev: dev, outPath: outPath, lockAt: t0.addingTimeInterval(3.0), grabAt: t0.addingTimeInterval(4.5)),
    queue: DispatchQueue(label: "cam.grab"))
session.addOutput(out)
session.commitConfiguration()
NotificationCenter.default.addObserver(forName: .AVCaptureSessionWasInterrupted, object: session, queue: .main) { _ in
    print("session interrupted")
}
session.startRunning()
DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
    print("isRunning=\(session.isRunning) inputs=\(session.inputs.count) outputs=\(session.outputs.count) activeFmt=\(CMVideoFormatDescriptionGetDimensions(dev.activeFormat.formatDescription).width)x\(CMVideoFormatDescriptionGetDimensions(dev.activeFormat.formatDescription).height)")
}

do {
    try dev.lockForConfiguration()
    if dev.isFocusModeSupported(.continuousAutoFocus) { dev.focusMode = .continuousAutoFocus }
    if dev.isExposureModeSupported(.continuousAutoExposure) { dev.exposureMode = .continuousAutoExposure }
    dev.unlockForConfiguration()
    print("set focus=\(dev.focusMode.rawValue) exposure=\(dev.exposureMode.rawValue) (AF+AE converge 3s, lock AE at 3s, grab at 4.5s)")
} catch { print("cfg failed: \(error)") }

DispatchQueue.global().asyncAfter(deadline: .now() + 20) { print("timeout: no frame"); exit(2) }
RunLoop.main.run()