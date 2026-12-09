import AVFoundation
import CoreMedia
import CoreImage
import ImageIO
import Foundation

let args = CommandLine.arguments
let outPath = args.count > 1 ? args[1] : NSTemporaryDirectory() + "wall-4k-avf.png"

guard let dev = AVCaptureDevice.DiscoverySession(
    deviceTypes: [.external, .builtInWideAngleCamera],
    mediaType: .video, position: .unspecified)
    .devices.first(where: { $0.localizedName.lowercased().contains("emeet") }) else {
    print("EMEET not found"); exit(1)
}

final class Grabber: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    let outPath: String
    let grabAt: Date
    private var grabbed = false
    private var firstAt: Date?
    init(outPath: String, grabAt: Date) { self.outPath = outPath; self.grabAt = grabAt }
    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        let now = Date()
        if firstAt == nil { firstAt = now; print("first buffer") }
        guard !grabbed, now >= grabAt, let pb = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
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
        exit(0)
    }
}

let session = AVCaptureSession()
session.beginConfiguration()
guard let input = try? AVCaptureDeviceInput(device: dev) else { print("input failed"); exit(1) }
session.addInput(input)
let out = AVCaptureVideoDataOutput()
let t0 = Date()
let grabber = Grabber(outPath: outPath, grabAt: t0.addingTimeInterval(5.5))
out.setSampleBufferDelegate(grabber, queue: DispatchQueue(label: "cam.grab"))
print("delegate installed")
session.addOutput(out)
session.commitConfiguration()
session.startRunning()
print("session running")

DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
    do {
        try dev.lockForConfiguration()
        for f in dev.formats {
            let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
            if dim.width == 3840 { dev.activeFormat = f }
        }
        if dev.isFocusModeSupported(.continuousAutoFocus) { dev.focusMode = .continuousAutoFocus }
        if dev.isExposureModeSupported(.continuousAutoExposure) { dev.exposureMode = .continuousAutoExposure }
        dev.unlockForConfiguration()
        let d = CMVideoFormatDescriptionGetDimensions(dev.activeFormat.formatDescription)
        print("t+1s: fmt=\(d.width)x\(d.height) focus=\(dev.focusMode.rawValue) exp=\(dev.exposureMode.rawValue)")
    } catch { print("t+1s failed: \(error)") }
}
DispatchQueue.main.asyncAfter(deadline: .now() + 4.5) {
    do {
        try dev.lockForConfiguration()
        if dev.isExposureModeSupported(.locked) { dev.exposureMode = .locked }
        dev.unlockForConfiguration()
        print("t+4.5s: exposure locked (exp=\(dev.exposureMode.rawValue))")
    } catch { print("t+4.5s failed: \(error)") }
}
DispatchQueue.global().asyncAfter(deadline: .now() + 20) { print("timeout: no frame"); exit(2) }
RunLoop.main.run()