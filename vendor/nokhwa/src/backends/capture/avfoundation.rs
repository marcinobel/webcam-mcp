/*
 * Copyright 2022 l1npengtul <l1npengtul@protonmail.com> / The Nokhwa Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
#[cfg(target_os = "macos")]
use flume::{Receiver, Sender};
#[cfg(target_os = "macos")]
use nokhwa_bindings_macos::{
    probe_video, AVCaptureDevice, AVCaptureDeviceInput, AVCaptureMovieFileOutput,
    AVCaptureSession, AVCaptureVideoCallback, AVCaptureVideoDataOutput, MovieRecordingDelegate,
    VideoInfo,
};
use nokhwa_core::{
    buffer::Buffer,
    error::NokhwaError,
    traits::CaptureBackendTrait,
    types::{
        ApiBackend, CameraControl, CameraFormat, CameraIndex, CameraInfo, ControlValueSetter,
        FrameFormat, KnownCameraControl, RequestedFormat, Resolution,
    },
};
#[cfg(target_os = "macos")]
use nokhwa_core::{pixel_format::RgbFormat, types::RequestedFormatType};
#[cfg(target_os = "macos")]
use std::{
    ffi::CString,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use std::{borrow::Cow, collections::HashMap};

/// The backend struct that interfaces with V4L2.
/// To see what this does, please see [`CaptureBackendTrait`].
/// # Quirks
/// - While working with `iOS` is allowed, it is not officially supported and may not work.
/// - You **must** call [`nokhwa_initialize`](crate::nokhwa_initialize) **before** doing anything with `AVFoundation`.
/// - This only works on 64 bit platforms.
/// - FPS adjustment does not work.
/// - If permission has not been granted and you call `init()` it will error.
#[cfg_attr(feature = "docs-features", doc(cfg(feature = "input-avfoundation")))]
#[cfg(target_os = "macos")]
pub struct AVFoundationCaptureDevice {
    device: AVCaptureDevice,
    dev_input: Option<AVCaptureDeviceInput>,
    session: Option<AVCaptureSession>,
    data_out: Option<AVCaptureVideoDataOutput>,
    data_collect: Option<AVCaptureVideoCallback>,
    info: CameraInfo,
    buffer_name: CString,
    format: CameraFormat,
    frame_buffer_receiver: Arc<Receiver<(Vec<u8>, FrameFormat, Option<Duration>)>>,
    fbufsnd: Arc<Sender<(Vec<u8>, FrameFormat, Option<Duration>)>>,
}

#[cfg(target_os = "macos")]
impl AVFoundationCaptureDevice {
    /// Creates a new capture device using the `AVFoundation` backend. Indexes are gives to devices by the OS, and usually numbered by order of discovery.
    ///
    /// If `camera_format` is `None`, it will be spawned with with 640x480@15 FPS, MJPEG [`CameraFormat`] default.
    /// # Errors
    /// This function will error if the camera is currently busy or if `AVFoundation` can't read device information, or permission was not given by the user.
    pub fn new(index: &CameraIndex, req_fmt: RequestedFormat) -> Result<Self, NokhwaError> {
        let mut device = AVCaptureDevice::new(index)?;

        // device.lock()?;
        let formats = device.supported_formats()?;
        let camera_fmt = req_fmt.fulfill(&formats).ok_or_else(|| {
            NokhwaError::OpenDeviceError("Cannot fulfill request".to_string(), req_fmt.to_string())
        })?;
        device.set_all(camera_fmt)?;

        let device_descriptor = device.info().clone();
        let buffername =
            CString::new(format!("{}_INDEX{}_", device_descriptor, index)).map_err(|why| {
                NokhwaError::StructureError {
                    structure: "CString Buffername".to_string(),
                    error: why.to_string(),
                }
            })?;

        // Patched by webcam-mcp: an unbounded queue grows at 30-60 fps while a
        // warm session is idle (~130 MB/s for 1080p YUYV). One slot is enough:
        // `frame()` receives then drains, and a one-frame flush leaves the
        // queue empty so the next grab is newly delivered. The producer drops
        // frames when full.
        let (send, recv) = flume::bounded(1);
        Ok(AVFoundationCaptureDevice {
            device,
            dev_input: None,
            session: None,
            data_out: None,
            data_collect: None,
            info: device_descriptor,
            buffer_name: buffername,
            format: camera_fmt,
            frame_buffer_receiver: Arc::new(recv),
            fbufsnd: Arc::new(send),
        })
    }

    /// Creates a new capture device using the `AVFoundation` backend with desired settings.
    ///
    /// # Errors
    /// This function will error if the camera is currently busy or if `AVFoundation` can't read device information, or permission was not given by the user.
    #[deprecated(since = "0.10.0", note = "please use `new` instead.")]
    #[allow(clippy::cast_possible_truncation)]
    pub fn new_with(
        index: usize,
        width: u32,
        height: u32,
        fps: u32,
        fourcc: FrameFormat,
    ) -> Result<Self, NokhwaError> {
        let camera_format = CameraFormat::new_from(width, height, fourcc, fps);
        AVFoundationCaptureDevice::new(
            &CameraIndex::Index(index as u32),
            RequestedFormat::new::<RgbFormat>(RequestedFormatType::Exact(camera_format)),
        )
    }
}

#[cfg(target_os = "macos")]
#[allow(unexpected_cfgs)] // objc 0.2's msg_send! probes `cargo-clippy`
fn lock_device_exposure(device: &AVCaptureDevice) -> Result<(), String> {
    use objc::runtime::{Object, BOOL, NO};
    use objc::{msg_send, sel, sel_impl};

    let inner = device.inner();
    if !device.responds_to(sel!(isExposureModeSupported:)) {
        return Err("device does not report exposure mode support".to_string());
    }
    let supported: BOOL = unsafe { msg_send![inner, isExposureModeSupported: 0i64] };
    if supported == NO {
        return Err("locked exposure mode is not supported".to_string());
    }

    // `setExposureMode:` raises on devices that reject the write; unlock even
    // while unwinding so the device is never left locked.
    struct Unlock(*mut Object);
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                let _: () = msg_send![self.0, unlockForConfiguration];
            }));
        }
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let mut error: *mut Object = std::ptr::null_mut();
        let locked: BOOL = msg_send![inner, lockForConfiguration:&mut error];
        if locked == NO {
            return Err("lockForConfiguration failed".to_string());
        }
        let _guard = Unlock(inner);
        let _: () = msg_send![inner, setExposureMode: 0i64];
        Ok(())
    }));
    result.unwrap_or_else(|_| Err("AVFoundation raised while locking exposure".to_string()))
}

/// Record a short MP4 from a camera by opening a dedicated AVFoundation
/// session, settling, then adding `AVCaptureMovieFileOutput`. The caller must
/// reserve the camera; this opens a second session only after the registry's
/// warm session has been closed.
#[cfg(target_os = "macos")]
pub fn record_video(
    index: &CameraIndex,
    format: CameraFormat,
    path: &Path,
    duration: Duration,
    settle: Duration,
    lock_exposure: bool,
) -> Result<VideoInfo, NokhwaError> {
    let req = RequestedFormat::new::<RgbFormat>(RequestedFormatType::Exact(format));
    let mut device = AVFoundationCaptureDevice::new(index, req)?;
    device.open_stream()?;
    if !settle.is_zero() {
        std::thread::sleep(settle);
    }
    let lock_result = if lock_exposure {
        lock_device_exposure(&device.device)
    } else {
        Ok(())
    };

    let session = device
        .session
        .as_ref()
        .ok_or_else(|| NokhwaError::OpenStreamError("no AVFoundation session".to_string()))?;
    let output = AVCaptureMovieFileOutput::new();
    session.begin_configuration();
    let added = session.add_movie_output(&output);
    session.commit_configuration();
    added?;
    // Adding an output to an already-running session does not reliably form
    // its connection (the first start then finishes with "no data captured").
    // Restart the session, then re-apply the format that startRunning resets.
    session.stop();
    session.start()?;
    device.device.set_all(format)?;
    std::thread::sleep(Duration::from_millis(200));

    let (delegate, rx, started) = MovieRecordingDelegate::new();
    let path_str = path.to_string_lossy();
    output.start_recording(&path_str, &delegate)?;
    // `startRecording` returns before the first sample is written; compression
    // setup takes ~1 s on a UVC camera. `isRecording` flips early, so wait for
    // the delegate's didStart callback, then record for the requested time.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !started.load(std::sync::atomic::Ordering::SeqCst) {
        match rx.try_recv() {
            Ok(Err(e)) => return Err(NokhwaError::OpenStreamError(e)),
            Ok(Ok(())) => {
                return Err(NokhwaError::OpenStreamError(
                    "recording finished before it started".to_string(),
                ))
            }
            Err(flume::TryRecvError::Disconnected) => {
                return Err(NokhwaError::OpenStreamError(
                    "recording delegate dropped".to_string(),
                ))
            }
            Err(flume::TryRecvError::Empty) => {}
        }
        if Instant::now() >= start_deadline {
            output.stop_recording();
            return Err(NokhwaError::OpenStreamError(
                "recording did not start within 5s".to_string(),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(duration);
    output.stop_recording();
    let finished = rx.recv_timeout(duration + Duration::from_secs(15));

    session.begin_configuration();
    session.remove_movie_output(&output);
    session.commit_configuration();

    match finished {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(NokhwaError::OpenStreamError(e)),
        Err(e) => {
            return Err(NokhwaError::OpenStreamError(format!(
                "recording finish timeout: {e}"
            )))
        }
    }
    let mut info = probe_video(&path_str)?;
    match lock_result {
        Ok(()) => info.exposure_locked = lock_exposure,
        Err(reason) => {
            info.exposure_locked = false;
            info.exposure_lock_reason = Some(reason);
        }
    }
    Ok(info)
}

#[cfg(target_os = "macos")]
impl CaptureBackendTrait for AVFoundationCaptureDevice {
    fn backend(&self) -> ApiBackend {
        ApiBackend::AVFoundation
    }

    fn camera_info(&self) -> &CameraInfo {
        &self.info
    }

    fn refresh_camera_format(&mut self) -> Result<(), NokhwaError> {
        self.format = self.device.active_format()?;
        Ok(())
    }

    fn camera_format(&self) -> CameraFormat {
        self.format
    }

    fn set_camera_format(&mut self, new_fmt: CameraFormat) -> Result<(), NokhwaError> {
        self.device.set_all(new_fmt)?;
        self.format = new_fmt;
        Ok(())
    }

    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::cast_sign_loss)]
    fn compatible_list_by_resolution(
        &mut self,
        fourcc: FrameFormat,
    ) -> Result<HashMap<Resolution, Vec<u32>>, NokhwaError> {
        let supported_cfmt = self
            .device
            .supported_formats()?
            .into_iter()
            .filter(|x| x.format() != fourcc);
        let mut res_list = HashMap::new();
        for format in supported_cfmt {
            match res_list.get_mut(&format.resolution()) {
                Some(fpses) => Vec::push(fpses, format.frame_rate()),
                None => {
                    res_list.insert(format.resolution(), vec![format.frame_rate()]);
                }
            }
        }
        Ok(res_list)
    }

    fn compatible_fourcc(&mut self) -> Result<Vec<FrameFormat>, NokhwaError> {
        let mut formats = self
            .device
            .supported_formats()?
            .into_iter()
            .map(|fmt| fmt.format())
            .collect::<Vec<FrameFormat>>();
        formats.sort();
        formats.dedup();
        Ok(formats)
    }

    fn resolution(&self) -> Resolution {
        self.camera_format().resolution()
    }

    fn set_resolution(&mut self, new_res: Resolution) -> Result<(), NokhwaError> {
        let mut format = self.camera_format();
        format.set_resolution(new_res);
        self.set_camera_format(format)
    }

    fn frame_rate(&self) -> u32 {
        self.camera_format().frame_rate()
    }

    fn set_frame_rate(&mut self, new_fps: u32) -> Result<(), NokhwaError> {
        let mut format = self.camera_format();
        format.set_frame_rate(new_fps);
        self.set_camera_format(format)
    }

    fn frame_format(&self) -> FrameFormat {
        self.camera_format().format()
    }

    fn set_frame_format(&mut self, fourcc: FrameFormat) -> Result<(), NokhwaError> {
        let mut format = self.camera_format();
        format.set_format(fourcc);
        self.set_camera_format(format)
    }

    fn camera_control(&self, control: KnownCameraControl) -> Result<CameraControl, NokhwaError> {
        for ctrl in self.device.get_controls()? {
            if ctrl.control() == control {
                return Ok(ctrl);
            }
        }

        Err(NokhwaError::GetPropertyError {
            property: control.to_string(),
            error: "Not Found".to_string(),
        })
    }

    fn camera_controls(&self) -> Result<Vec<CameraControl>, NokhwaError> {
        self.device.get_controls()
    }

    fn set_camera_control(
        &mut self,
        id: KnownCameraControl,
        value: ControlValueSetter,
    ) -> Result<(), NokhwaError> {
        self.device.lock()?;
        let res = self.device.set_control(id, value);
        self.device.unlock();
        res
    }

    fn open_stream(&mut self) -> Result<(), NokhwaError> {
        // AVFoundation autoreleases internal references to the input, output,
        // and session while they are attached. Blocking worker threads have
        // no autorelease pool, so those references would never be released
        // (the input/output survive the session).
        objc::rc::autoreleasepool(|| self.open_stream_pooled())
    }

    fn is_stream_open(&self) -> bool {
        // Patched by webcam-mcp: the populated-session shortcut hid an
        // interrupted/stopped session. Interruption must force a reopen.
        match &self.session {
            Some(session) => !session.is_interrupted() && session.is_running(),
            None => false,
        }
    }

    fn frame(&mut self) -> Result<Buffer, NokhwaError> {
        self.refresh_camera_format()?;
        let cfmt = self.camera_format();
        // Patched by webcam-mcp: bounded wait. A stalled or unplugged device
        // must not block the capture task forever (the pipeline owns the
        // retry/deadline policy and maps a timeout to `grab_timeout`).
        let (bytes, _fmt, capture_ts) = match self
            .frame_buffer_receiver
            .recv_timeout(Duration::from_secs(2))
        {
            Ok(v) => v,
            Err(flume::RecvTimeoutError::Timeout) => {
                return Err(NokhwaError::ReadFrameError("timeout".to_string()))
            }
            Err(flume::RecvTimeoutError::Disconnected) => {
                return Err(NokhwaError::ReadFrameError("disconnected".to_string()))
            }
        };
        let buffer = Buffer::with_timestamp(cfmt.resolution(), &bytes, cfmt.format(), capture_ts);
        let _ = self.frame_buffer_receiver.drain();
        Ok(buffer)
    }

    fn frame_raw(&mut self) -> Result<Cow<'_, [u8]>, NokhwaError> {
        match self
            .frame_buffer_receiver
            .recv_timeout(Duration::from_secs(2))
        {
            Ok(recv) => Ok(Cow::from(recv.0)),
            Err(flume::RecvTimeoutError::Timeout) => {
                Err(NokhwaError::ReadFrameError("timeout".to_string()))
            }
            Err(flume::RecvTimeoutError::Disconnected) => {
                Err(NokhwaError::ReadFrameError("disconnected".to_string()))
            }
        }
    }

    fn stop_stream(&mut self) -> Result<(), NokhwaError> {
        // The removals and `stopRunning` autorelease internal references;
        // drain them on this thread before the wrappers are dropped.
        objc::rc::autoreleasepool(|| self.stop_stream_pooled())
    }
}

#[cfg(target_os = "macos")]
#[cfg(target_os = "macos")]
impl AVFoundationCaptureDevice {
    fn open_stream_pooled(&mut self) -> Result<(), NokhwaError> {
        let input = AVCaptureDeviceInput::new(&self.device)?;
        let session = AVCaptureSession::new();
        session.begin_configuration();
        session.add_input(&input)?;

        let bufname = &self.buffer_name;
        let videocallback = AVCaptureVideoCallback::new(bufname, &self.fbufsnd)?;
        let output = AVCaptureVideoDataOutput::new();
        output.add_delegate(&videocallback)?;
        output.set_frame_format(self.camera_format().format())?;
        session.add_output(&output)?;
        session.commit_configuration();
        session.start()?;

        // Patched by webcam-mcp: the session's default preset overrides the
        // device format on commit (and the old pre-commit refresh here threw
        // away the requested format). The proven recipe — see capture.swift —
        // is to set `activeFormat` after the session is running.
        if let Err(e) = self.device.set_all(self.format) {
            // Detach and drain before the locals drop: a callback may already
            // be queued on the delegate queue.
            output.remove_delegate();
            session.stop();
            videocallback.wait_until_idle();
            return Err(e);
        }

        self.dev_input = Some(input);
        self.session = Some(session);
        self.data_collect = Some(videocallback);
        self.data_out = Some(output);
        Ok(())
    }

    fn stop_stream_pooled(&mut self) -> Result<(), NokhwaError> {
        // Patched by webcam-mcp: tear down whatever exists. `is_stream_open`
        // is false for an interrupted or already-stopped session, but the
        // input/output can still be attached and callbacks can still be
        // queued, so an early return would leak them.
        if let Some(output) = &self.data_out {
            // Detach first: the output releases the delegate and its queue,
            // and no new capture callbacks can be enqueued.
            output.remove_delegate();
        }
        if let Some(session) = &self.session {
            // Apple's order: stop the pipeline, then reconfigure it without
            // the input/output. Removing the last input while running leaves
            // the CMIO graph registered on some macOS versions.
            session.stop();
        }
        if let (Some(session), Some(output)) = (&self.session, &self.data_out) {
            session.begin_configuration();
            session.remove_output(output);
        }
        if let (Some(session), Some(input)) = (&self.session, &self.dev_input) {
            session.remove_input(input);
        }
        if let Some(session) = &self.session {
            session.commit_configuration();
        }
        if let Some(callback) = &self.data_collect {
            // Wait for callbacks that were already queued before the delegate
            // is released below.
            callback.wait_until_idle();
        }

        self.frame_buffer_receiver.try_iter();
        self.dev_input = None;
        self.session = None;
        self.data_collect = None;
        self.data_out = None;

        Ok(())
    }
}

impl Drop for AVFoundationCaptureDevice {
    fn drop(&mut self) {
        if self.stop_stream().is_err() {}
        self.device.unlock();
    }
}

/// The backend struct that interfaces with V4L2.
/// To see what this does, please see [`CaptureBackendTrait`].
/// # Quirks
/// - While working with `iOS` is allowed, it is not officially supported and may not work.
/// - You **must** call [`nokhwa_initialize`](crate::nokhwa_initialize) **before** doing anything with `AVFoundation`.
/// - This only works on 64 bit platforms.
/// - FPS adjustment does not work.
/// - If permission has not been granted and you call `init()` it will error.
#[cfg_attr(feature = "docs-features", doc(cfg(feature = "input-avfoundation")))]
#[cfg(not(target_os = "macos"))]
pub struct AVFoundationCaptureDevice {}

#[cfg(not(target_os = "macos"))]
#[allow(unused_variables)]
#[allow(unreachable_code)]
impl AVFoundationCaptureDevice {
    /// Creates a new capture device using the `AVFoundation` backend. Indexes are gives to devices by the OS, and usually numbered by order of discovery.
    ///
    /// If `camera_format` is `None`, it will be spawned with with 640x480@15 FPS, MJPEG [`CameraFormat`] default.
    /// # Errors
    /// This function will error if the camera is currently busy or if `AVFoundation` can't read device information, or permission was not given by the user.
    pub fn new(index: &CameraIndex, req_fmt: RequestedFormat) -> Result<Self, NokhwaError> {
        todo!()
    }

    /// Creates a new capture device using the `AVFoundation` backend with desired settings.
    ///
    /// # Errors
    /// This function will error if the camera is currently busy or if `AVFoundation` can't read device information, or permission was not given by the user.
    #[deprecated(since = "0.10.0", note = "please use `new` instead.")]
    #[allow(clippy::cast_possible_truncation)]
    pub fn new_with(
        index: usize,
        width: u32,
        height: u32,
        fps: u32,
        fourcc: FrameFormat,
    ) -> Result<Self, NokhwaError> {
        todo!()
    }
}

#[cfg(not(target_os = "macos"))]
#[allow(unreachable_code)]
impl CaptureBackendTrait for AVFoundationCaptureDevice {
    fn backend(&self) -> ApiBackend {
        todo!()
    }

    fn camera_info(&self) -> &CameraInfo {
        todo!()
    }

    fn refresh_camera_format(&mut self) -> Result<(), NokhwaError> {
        todo!()
    }

    fn camera_format(&self) -> CameraFormat {
        todo!()
    }

    fn set_camera_format(&mut self, _: CameraFormat) -> Result<(), NokhwaError> {
        todo!()
    }

    fn compatible_list_by_resolution(
        &mut self,
        _: FrameFormat,
    ) -> Result<HashMap<Resolution, Vec<u32>>, NokhwaError> {
        todo!()
    }

    fn compatible_fourcc(&mut self) -> Result<Vec<FrameFormat>, NokhwaError> {
        todo!()
    }

    fn resolution(&self) -> Resolution {
        todo!()
    }

    fn set_resolution(&mut self, _: Resolution) -> Result<(), NokhwaError> {
        todo!()
    }

    fn frame_rate(&self) -> u32 {
        todo!()
    }

    fn set_frame_rate(&mut self, _: u32) -> Result<(), NokhwaError> {
        todo!()
    }

    fn frame_format(&self) -> FrameFormat {
        todo!()
    }

    fn set_frame_format(&mut self, _: FrameFormat) -> Result<(), NokhwaError> {
        todo!()
    }

    fn camera_control(&self, _: KnownCameraControl) -> Result<CameraControl, NokhwaError> {
        todo!()
    }

    fn camera_controls(&self) -> Result<Vec<CameraControl>, NokhwaError> {
        todo!()
    }

    fn set_camera_control(
        &mut self,
        _: KnownCameraControl,
        _: ControlValueSetter,
    ) -> Result<(), NokhwaError> {
        todo!()
    }

    fn open_stream(&mut self) -> Result<(), NokhwaError> {
        todo!()
    }

    fn is_stream_open(&self) -> bool {
        todo!()
    }

    fn frame(&mut self) -> Result<Buffer, NokhwaError> {
        todo!()
    }

    fn frame_raw(&mut self) -> Result<Cow<'_, [u8]>, NokhwaError> {
        todo!()
    }

    fn stop_stream(&mut self) -> Result<(), NokhwaError> {
        todo!()
    }
}

#[cfg(not(target_os = "macos"))]
#[allow(unreachable_code)]
impl Drop for AVFoundationCaptureDevice {
    fn drop(&mut self) {
        todo!()
    }
}
