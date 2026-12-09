import AVFoundation
import CoreMedia
import CoreVideo
import CoreImage
import ImageIO
import Foundation

let args = CommandLine.arguments
let outPath = args.count > 1 ? args[1] : NSTemporaryDirectory() + "wall-4k-avf.png"

func fourcc(_ v: UInt32) -> String {
    let b = [UInt8((v >> 24) & 0xff), UInt8((v >> 16) & 0xff), UInt8((v >> 8) & 0xff), UInt8(v & 0xff)]
    return String(bytes: b, encoding: .ascii) ?? "\(v)"
}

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
        // Prefer 4K bi-planar 420v at 30 fps: the capture pipeline labels
        // 420v/420f as YUYV, and packed yuvs can carry row padding. Fall back
        // to any 4K format if the exact one is absent.
        let target = dev.formats.first(where: { f in
            let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
            let subtype = f.formatDescription.mediaSubType.rawValue
            let is420v = subtype == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                || subtype == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            let supports30 = f.videoSupportedFrameRateRanges.contains {
                $0.minFrameRate <= 30 && $0.maxFrameRate >= 30
            }
            return dim.width == 3840 && dim.height == 2160 && is420v && supports30
        }) ?? dev.formats.first(where: {
            let dim = CMVideoFormatDescriptionGetDimensions($0.formatDescription)
            return dim.width == 3840 && dim.height == 2160
        })
        if let f = target {
            dev.activeFormat = f
            let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
            let fps = f.videoSupportedFrameRateRanges
                .map { "\($0.minFrameRate)-\($0.maxFrameRate)" }.joined(separator: ",")
            print("t+1s: chose \(dim.width)x\(dim.height) fourcc=\(fourcc(f.formatDescription.mediaSubType.rawValue)) fps=[\(fps)]")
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