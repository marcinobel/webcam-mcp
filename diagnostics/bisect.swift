import AVFoundation
import CoreMedia
import Foundation

let mode = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "controls"

guard let dev = AVCaptureDevice.DiscoverySession(
    deviceTypes: [.external, .builtInWideAngleCamera],
    mediaType: .video, position: .unspecified)
    .devices.first(where: { $0.localizedName.lowercased().contains("emeet") }) else {
    print("no camera"); exit(1)
}

if mode == "controls" || mode == "both" {
    do {
        try dev.lockForConfiguration()
        if dev.isFocusModeSupported(.continuousAutoFocus) { dev.focusMode = .continuousAutoFocus }
        if dev.isExposureModeSupported(.continuousAutoExposure) { dev.exposureMode = .continuousAutoExposure }
        dev.unlockForConfiguration()
        print("controls set: focus=\(dev.focusMode.rawValue) exp=\(dev.exposureMode.rawValue)")
    } catch { print("controls failed: \(error)") }
}
if mode == "format" || mode == "both" {
    do {
        try dev.lockForConfiguration()
        for f in dev.formats {
            let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
            if dim.width == 3840 { dev.activeFormat = f }
        }
        dev.unlockForConfiguration()
        print("format set")
    } catch { print("format failed: \(error)") }
}

final class C: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    var n = 0
    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        n += 1
        if n % 30 == 1 {
            let pb = CMSampleBufferGetImageBuffer(sampleBuffer)
            print("frame \(n) \(pb.map { CVPixelBufferGetWidth($0) } ?? 0)x\(pb.map { CVPixelBufferGetHeight($0) } ?? 0)")
        }
    }
}

let session = AVCaptureSession()
session.beginConfiguration()
guard let input = try? AVCaptureDeviceInput(device: dev) else { print("no input"); exit(1) }
session.addInput(input)
let out = AVCaptureVideoDataOutput()
let c = C()
out.setSampleBufferDelegate(c, queue: DispatchQueue(label: "q"))
session.addOutput(out)
session.commitConfiguration()
session.startRunning()
if mode == "post" {
    DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
        do {
            try dev.lockForConfiguration()
            for f in dev.formats {
                let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
                if dim.width == 3840 { dev.activeFormat = f }
            }
            dev.unlockForConfiguration()
            print("post: format set to 4K")
        } catch { print("post failed: \(error)") }
    }
}
DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
    let d = CMVideoFormatDescriptionGetDimensions(dev.activeFormat.formatDescription)
    print("running=\(session.isRunning) fmt=\(d.width)x\(d.height)")
}
DispatchQueue.global().asyncAfter(deadline: .now() + 8) {
    print("mode=\(mode) total frames=\(c.n)")
    exit(0)
}
RunLoop.main.run()