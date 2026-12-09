import AVFoundation
import CoreMedia
import Foundation

guard let dev = AVCaptureDevice.DiscoverySession(
    deviceTypes: [.external, .builtInWideAngleCamera],
    mediaType: .video, position: .unspecified)
    .devices.first(where: { $0.localizedName.lowercased().contains("emeet") }) else {
    print("no camera"); exit(1)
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
print("running=\(session.isRunning)")
DispatchQueue.global().asyncAfter(deadline: .now() + 8) {
    print("total frames=\(c.n)")
    exit(0)
}
RunLoop.main.run()