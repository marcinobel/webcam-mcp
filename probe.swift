import AVFoundation
import CoreMedia

func fourcc(_ v: UInt32) -> String {
    let b = [UInt8((v >> 24) & 0xff), UInt8((v >> 16) & 0xff), UInt8((v >> 8) & 0xff), UInt8(v & 0xff)]
    return String(bytes: b, encoding: .ascii) ?? "\(v)"
}

// `--all` prints every format; without it, only formats >= 1920 px wide.
let allFormats = CommandLine.arguments.contains("--all")

let disc = AVCaptureDevice.DiscoverySession(
    deviceTypes: [.builtInWideAngleCamera, .external],
    mediaType: .video, position: .unspecified)
print("devices: \(disc.devices.count)")
for d in disc.devices {
    print("=== \(d.localizedName) ===")
    print("focus: cur=\(d.focusMode.rawValue) auto=\(d.isFocusModeSupported(.autoFocus)) locked=\(d.isFocusModeSupported(.locked)) contAF=\(d.isFocusModeSupported(.continuousAutoFocus)) poiSup=\(d.isFocusPointOfInterestSupported) poi=\(d.focusPointOfInterest)")
    print("exposure: cur=\(d.exposureMode.rawValue) locked=\(d.isExposureModeSupported(.locked)) cont=\(d.isExposureModeSupported(.continuousAutoExposure))")
    print("wb: cur=\(d.whiteBalanceMode.rawValue) auto=\(d.isWhiteBalanceModeSupported(.autoWhiteBalance)) locked=\(d.isWhiteBalanceModeSupported(.locked))")
    for f in d.formats {
        let dim = CMVideoFormatDescriptionGetDimensions(f.formatDescription)
        if !allFormats && dim.width < 1920 { continue }
        let fps = f.videoSupportedFrameRateRanges.map { "\($0.minFrameRate)-\($0.maxFrameRate)" }.joined(separator: ",")
        print("fmt: \(dim.width)x\(dim.height) fps=[\(fps)] fourcc=\(fourcc(f.formatDescription.mediaSubType.rawValue))")
    }
}
