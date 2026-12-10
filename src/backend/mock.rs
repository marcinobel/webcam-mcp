//! In-memory fake cameras for tests (plan §3 `tests/mock_backend`, §5 take-out
//! protocol, §9 P1 acceptance). Compiled into the library so unit tests,
//! integration tests, and tool tests share one fixture.
//!
//! The mock behaves honestly: unknown controls and out-of-range values are
//! rejected with the same §4 error codes the real backend must produce, so
//! server-side tests exercise the real rejection paths.

use super::{
    ActiveFormat, CameraBackend, CameraDescriptor, CameraSession, Capabilities, ControlDescriptor,
    ControlValue, Error, FormatDescriptor, FormatRequest, Frame, Range, Result, ValueType,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

fn standard_formats() -> Vec<FormatDescriptor> {
    vec![
        FormatDescriptor {
            width: 3840,
            height: 2160,
            fps: 30.0,
            fourcc: "YUY2".into(),
        },
        FormatDescriptor {
            width: 1920,
            height: 1080,
            fps: 30.0,
            fourcc: "YUY2".into(),
        },
        FormatDescriptor {
            width: 1280,
            height: 720,
            fps: 30.0,
            fourcc: "YUY2".into(),
        },
        FormatDescriptor {
            width: 640,
            height: 480,
            fps: 30.0,
            fourcc: "YUY2".into(),
        },
    ]
}

fn standard_controls() -> Vec<ControlDescriptor> {
    vec![
        ControlDescriptor {
            id: "brightness".into(),
            label: "Brightness".into(),
            value_type: ValueType::Int,
            range: Some(Range {
                min: 0.0,
                max: 100.0,
                step: Some(1.0),
            }),
            default: Some(ControlValue::Int(50)),
            auto_supported: false,
            manual_supported: true,
            current: Some(ControlValue::Int(50)),
        },
        ControlDescriptor {
            id: "focus_auto".into(),
            label: "Autofocus".into(),
            value_type: ValueType::Bool,
            range: None,
            default: Some(ControlValue::Bool(true)),
            auto_supported: true,
            manual_supported: true,
            current: Some(ControlValue::Bool(true)),
        },
        ControlDescriptor {
            id: "exposure_auto".into(),
            label: "Auto-Exposure".into(),
            value_type: ValueType::Bool,
            range: None,
            default: Some(ControlValue::Bool(true)),
            auto_supported: true,
            manual_supported: true,
            current: Some(ControlValue::Bool(true)),
        },
    ]
}

/// Synthetic RGB24 gradient at the session's current format — small formats
/// only in tests; a 4K frame is ~24 MB.
fn synthetic_frame(width: u32, height: u32) -> Frame {
    let (w, h) = (width as usize, height as usize);
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 3;
            rgb[i] = (x % 256) as u8;
            rgb[i + 1] = (y % 256) as u8;
            rgb[i + 2] = 128;
        }
    }
    Frame {
        rgb,
        width,
        height,
        captured_at: std::time::Instant::now(),
        timestamp: None,
    }
}

#[derive(Debug, Clone)]
pub struct MockSession {
    pub format: ActiveFormat,
    pub controls: Vec<ControlDescriptor>,
    /// Fail this many `grab()` calls (with `grab_timeout`) before succeeding —
    /// exercises the §7 step-4 retry path.
    pub grab_failures_left: usize,
    pub grab_count: usize,
    /// When set, every returned frame claims this age (for stale-frame tests).
    pub stale_by: Option<std::time::Duration>,
    /// When set, frames use these dimensions instead of the session format
    /// (for the frame/format mismatch guard).
    pub frame_size: Option<(u32, u32)>,
    /// Fail every `controls()` read with a backend error.
    pub fail_controls: bool,
    /// Reject this control id on every write (simulates a persisted value the
    /// camera no longer accepts when the session opens).
    pub reject_control: Option<String>,
    /// Delay every `flush()` by this long (for deadline tests).
    pub flush_delay: Option<std::time::Duration>,
    pub closed: bool,
    /// Successful `set_control` calls, in order (pipeline tests observe mode
    /// re-entry and lock ordering).
    pub control_writes: Vec<(String, ControlValue)>,
    /// Shared across sessions from one `MockBackend` so registry tests can
    /// observe restore-on-close after the session object is dropped.
    pub ledger: Option<Arc<Mutex<MockLedger>>>,
    /// Per-device state shared by every session from one backend: controls
    /// persist across sessions and the queue carries real frames (plan §4.1).
    pub shared: Option<Arc<Mutex<HashMap<u32, MockDeviceState>>>>,
    pub device_index: u32,
}

/// Cross-session device state (plan §4.1): a two-slot frame FIFO and controls
/// whose current values survive close/reopen.
#[derive(Debug, Default)]
pub struct MockDeviceState {
    pub controls: Vec<ControlDescriptor>,
    pub queue: VecDeque<Frame>,
    pub write_count: usize,
}

/// Cross-session observations for registry tests.
#[derive(Debug, Default)]
pub struct MockLedger {
    pub writes: Vec<(String, ControlValue)>,
    pub closed_controls: Vec<Vec<ControlDescriptor>>,
}

impl MockSession {
    pub fn new_small() -> Self {
        Self {
            format: ActiveFormat {
                width: 64,
                height: 48,
                fps: 30.0,
                fps_estimated: false,
                fourcc: "YUY2".into(),
            },
            controls: standard_controls(),
            grab_failures_left: 0,
            grab_count: 0,
            stale_by: None,
            frame_size: None,
            fail_controls: false,
            reject_control: None,
            flush_delay: None,
            closed: false,
            control_writes: Vec::new(),
            ledger: None,
            shared: None,
            device_index: 0,
        }
    }
}

impl CameraSession for MockSession {
    fn active_format(&mut self) -> Result<ActiveFormat> {
        Ok(self.format.clone())
    }

    fn controls(&mut self) -> Result<Vec<ControlDescriptor>> {
        if self.fail_controls {
            return Err(Error::Backend("mock controls read failed".into()));
        }
        if let Some(shared) = &self.shared {
            if let Some(state) = shared.lock().unwrap().get(&self.device_index) {
                return Ok(state.controls.clone());
            }
        }
        Ok(self.controls.clone())
    }

    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()> {
        if self.closed {
            return Err(Error::DeviceOffline("mock session closed".into()));
        }
        let mut shared_guard = self.shared.as_ref().map(|shared| shared.lock().unwrap());
        let mut state = shared_guard
            .as_mut()
            .and_then(|states| states.get_mut(&self.device_index));
        let c = match state.as_deref_mut() {
            Some(state) => state.controls.iter_mut().find(|c| c.id == id),
            None => self.controls.iter_mut().find(|c| c.id == id),
        }
        .ok_or_else(|| Error::NotSupportedByCamera {
            control: id.into(),
            reason: "unknown control".into(),
        })?;
        if !c.manual_supported && !c.auto_supported {
            return Err(Error::NotExposedByBackend { feature: id.into() });
        }
        if self.reject_control.as_deref() == Some(id) {
            return Err(Error::Backend("injected open rejection".into()));
        }
        let type_ok = matches!(
            (&value, c.value_type),
            (ControlValue::Bool(_), ValueType::Bool)
                | (ControlValue::Int(_), ValueType::Int)
                | (ControlValue::Float(_), ValueType::Float)
        );
        if !type_ok {
            return Err(Error::InvalidParam(format!(
                "control '{id}' expects {:?}, got {value}",
                c.value_type
            )));
        }
        if let Some(r) = c.range {
            let num = match &value {
                ControlValue::Int(v) => Some(*v as f64),
                ControlValue::Float(v) => Some(*v),
                _ => None,
            };
            if let Some(v) = num {
                if v < r.min || v > r.max {
                    return Err(Error::OutOfRange {
                        control: id.into(),
                        value: value.to_string(),
                        range: format!("{}..{}", r.min, r.max),
                    });
                }
            }
        }
        c.current = Some(value.clone());
        if let Some(state) = state {
            state.write_count += 1;
        }
        self.control_writes.push((id.to_string(), value.clone()));
        if let Some(ledger) = &self.ledger {
            ledger.lock().unwrap().writes.push((id.to_string(), value));
        }
        Ok(())
    }

    fn set_format(&mut self, f: &FormatRequest) -> Result<ActiveFormat> {
        let mut fmt = self.format.clone();
        if let Some(w) = f.width {
            fmt.width = w;
        }
        if let Some(h) = f.height {
            fmt.height = h;
        }
        if let Some(fps) = f.fps {
            fmt.fps = fps;
        }
        if let Some(fc) = &f.fourcc {
            fmt.fourcc = fc.clone();
        }
        self.format = fmt.clone();
        Ok(fmt)
    }

    fn grab(&mut self) -> Result<Frame> {
        if self.closed {
            return Err(Error::DeviceOffline("mock session closed".into()));
        }
        if self.grab_failures_left > 0 {
            self.grab_failures_left -= 1;
            return Err(Error::GrabTimeout);
        }
        self.grab_count += 1;
        if let Some(shared) = &self.shared {
            let queued = shared
                .lock()
                .unwrap()
                .get_mut(&self.device_index)
                .and_then(|state| state.queue.pop_front());
            if let Some(frame) = queued {
                return Ok(frame);
            }
        }
        let (width, height) = self
            .frame_size
            .unwrap_or((self.format.width, self.format.height));
        let mut frame = synthetic_frame(width, height);
        frame.timestamp = self.stale_by.map(|age| std::time::Instant::now() - age);
        Ok(frame)
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(delay) = self.flush_delay {
            std::thread::sleep(delay);
        }
        if let Some(shared) = &self.shared {
            if let Some(state) = shared.lock().unwrap().get_mut(&self.device_index) {
                // One-slot semantics at the consumer: a flush discards every
                // queued frame, and the next grab is newly delivered.
                state.queue.clear();
            }
            self.grab_count += 1;
            return Ok(());
        }
        self.grab().map(|_| ())
    }

    fn record_video(
        &mut self,
        req: &crate::backend::VideoRequest,
    ) -> Result<crate::backend::VideoRecording> {
        if self.closed {
            return Err(Error::DeviceOffline("mock session closed".into()));
        }
        std::fs::write(&req.path, b"mock mp4\n")
            .map_err(|e| Error::Backend(format!("mock video write: {e}")))?;
        Ok(crate::backend::VideoRecording {
            duration_ms: req.duration.as_millis() as u64,
            width: self.format.width,
            height: self.format.height,
            fps: self.format.fps,
            warm: false,
            exposure_locked: req.lock_exposure,
            exposure_lock_reason: None,
        })
    }

    fn close(&mut self) -> Result<()> {
        self.closed = true;
        let controls = if let Some(shared) = &self.shared {
            shared
                .lock()
                .unwrap()
                .get(&self.device_index)
                .map(|state| state.controls.clone())
                .unwrap_or_else(|| self.controls.clone())
        } else {
            self.controls.clone()
        };
        if let Some(ledger) = &self.ledger {
            ledger.lock().unwrap().closed_controls.push(controls);
        }
        Ok(())
    }
}

pub struct MockBackend {
    pub descriptors: Vec<CameraDescriptor>,
    /// Injected failure on every `open()` — e.g. `Error::TccDenied`,
    /// `Error::DeviceOffline` — for the §9 acceptance paths.
    pub fail_open_with: Option<Error>,
    /// Injected failure on every `capabilities()` probe.
    pub fail_capabilities_with: Option<Error>,
    /// Injected failure on every `list()` call (mutable so a test can grant
    /// permission/replug later).
    pub fail_list_with: Arc<Mutex<Option<Error>>>,
    /// When set, `list()` returns this set instead of the built-in cameras
    /// (mutable for unplug/replug tests).
    pub descriptors_override: Arc<Mutex<Option<Vec<CameraDescriptor>>>>,
    /// Delay every `list()` call (startup `ensure_ready` tests).
    pub list_delay: Option<std::time::Duration>,
    /// Reject this control id on every session opened after it is set.
    pub reject_control_on_open: Arc<Mutex<Option<String>>>,
    /// Seed value for `MockSession::grab_failures_left` on every new session.
    pub grab_failures_on_open: usize,
    pub open_count: Arc<Mutex<usize>>,
    /// Shared observations across every session this backend opens.
    pub ledger: Arc<Mutex<MockLedger>>,
    /// Per-device shared state (persisted controls + two-slot FIFO).
    pub device_states: Arc<Mutex<HashMap<u32, MockDeviceState>>>,
}

impl MockBackend {
    /// One built-in-like camera (index 0) and one S600-like camera (index 1),
    /// mirroring `system_profiler SPCameraDataType` output on the dev machine.
    pub fn new() -> Self {
        Self {
            descriptors: vec![
                CameraDescriptor {
                    backend: "mock-avf".into(),
                    index: 0,
                    unique_string: Some("builtin-6C707041".into()),
                    human_name: "MacBook Pro Camera".into(),
                },
                CameraDescriptor {
                    backend: "mock-avf".into(),
                    index: 1,
                    unique_string: Some("s600-0x143100328f00e6".into()),
                    human_name: "EMEET SmartCam S600".into(),
                },
            ],
            fail_open_with: None,
            fail_capabilities_with: None,
            fail_list_with: Arc::new(Mutex::new(None)),
            descriptors_override: Arc::new(Mutex::new(None)),
            list_delay: None,
            reject_control_on_open: Arc::new(Mutex::new(None)),
            grab_failures_on_open: 0,
            open_count: Arc::new(Mutex::new(0)),
            ledger: Arc::new(Mutex::new(MockLedger::default())),
            device_states: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Seed the two-slot queue with a frame the next `grab()` will return.
    pub fn enqueue_frame(&self, index: u32, frame: Frame) {
        let mut states = self.device_states.lock().unwrap();
        let state = states.entry(index).or_insert_with(|| MockDeviceState {
            controls: standard_controls(),
            ..Default::default()
        });
        if state.queue.len() >= 2 {
            state.queue.pop_front();
        }
        state.queue.push_back(frame);
    }

    /// Successful control writes recorded on the shared device state.
    pub fn write_count(&self, index: u32) -> usize {
        self.device_states
            .lock()
            .unwrap()
            .get(&index)
            .map(|state| state.write_count)
            .unwrap_or(0)
    }
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraBackend for MockBackend {
    fn id(&self) -> &'static str {
        "mock"
    }

    fn list(&self) -> Result<Vec<CameraDescriptor>> {
        if let Some(delay) = self.list_delay {
            std::thread::sleep(delay);
        }
        if let Some(e) = self.fail_list_with.lock().unwrap().clone() {
            return Err(e);
        }
        if let Some(override_list) = self.descriptors_override.lock().unwrap().clone() {
            return Ok(override_list);
        }
        Ok(self.descriptors.clone())
    }

    fn capabilities(&self, _d: &CameraDescriptor) -> Result<Capabilities> {
        if let Some(e) = &self.fail_capabilities_with {
            return Err(e.clone());
        }
        Ok(Capabilities {
            formats: standard_formats(),
            controls: standard_controls(),
        })
    }

    fn open(
        &self,
        _d: &CameraDescriptor,
        fmt: Option<&FormatRequest>,
    ) -> Result<Box<dyn CameraSession + Send>> {
        if let Some(e) = &self.fail_open_with {
            return Err(e.clone());
        }
        *self.open_count.lock().unwrap() += 1;
        let mut session = MockSession::new_small();
        session.grab_failures_left = self.grab_failures_on_open;
        if let Some(f) = fmt {
            session = MockSession {
                format: ActiveFormat {
                    width: f.width.unwrap_or(1920),
                    height: f.height.unwrap_or(1080),
                    fps: f.fps.unwrap_or(30.0),
                    fps_estimated: false,
                    fourcc: f.fourcc.clone().unwrap_or_else(|| "YUY2".into()),
                },
                ..MockSession::new_small()
            };
        }
        session.grab_failures_left = self.grab_failures_on_open;
        session.reject_control = self.reject_control_on_open.lock().unwrap().clone();
        session.ledger = Some(self.ledger.clone());
        {
            let mut states = self.device_states.lock().unwrap();
            states.entry(_d.index).or_insert_with(|| MockDeviceState {
                controls: standard_controls(),
                ..Default::default()
            });
        }
        session.shared = Some(self.device_states.clone());
        session.device_index = _d.index;
        if let Some(state) = self.device_states.lock().unwrap().get(&_d.index) {
            session.controls = state.controls.clone();
        }
        Ok(Box::new(session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_read_only_controls_have_distinct_codes() {
        let mut s = MockSession::new_small();
        s.controls.push(ControlDescriptor {
            id: "iso".into(),
            label: "ISO".into(),
            value_type: ValueType::Int,
            range: Some(Range {
                min: 0.0,
                max: 100.0,
                step: None,
            }),
            default: None,
            auto_supported: false,
            manual_supported: false,
            current: Some(ControlValue::Int(100)),
        });

        let unknown = s.set_control("nope", ControlValue::Bool(true)).unwrap_err();
        assert_eq!(unknown.code(), "not_supported_by_camera");
        let read_only = s.set_control("iso", ControlValue::Int(200)).unwrap_err();
        assert_eq!(read_only.code(), "not_exposed_by_backend");
    }

    #[test]
    fn controls_persist_across_sessions() {
        let backend = MockBackend::new();
        let device = backend.descriptors[1].clone();
        let mut first = backend.open(&device, None).unwrap();
        first
            .set_control("brightness", ControlValue::Int(70))
            .unwrap();
        drop(first);

        let mut second = backend.open(&device, None).unwrap();
        let brightness = second
            .controls()
            .unwrap()
            .into_iter()
            .find(|c| c.id == "brightness")
            .expect("brightness");
        assert_eq!(brightness.current, Some(ControlValue::Int(70)));
        assert_eq!(backend.write_count(device.index), 1);
    }

    #[test]
    fn flush_drains_the_two_slot_queue() {
        let backend = MockBackend::new();
        let device = backend.descriptors[1].clone();
        let mut queued = synthetic_frame(32, 24);
        queued.timestamp = Some(std::time::Instant::now());
        backend.enqueue_frame(device.index, queued.clone());
        backend.enqueue_frame(device.index, queued);

        let mut session = backend.open(&device, None).unwrap();
        session.flush().unwrap();
        let frame = session.grab().unwrap();
        assert_eq!(
            (frame.width, frame.height),
            (64, 48),
            "flush must discard the queued 32x24 frames"
        );
        assert!(
            frame.timestamp.is_none(),
            "a fresh frame, not one of the queued frames"
        );
    }

    #[test]
    fn rejected_write_does_not_increment_the_counter() {
        let backend = MockBackend::new();
        let device = backend.descriptors[1].clone();
        let mut session = backend.open(&device, None).unwrap();
        assert!(session
            .set_control("brightness", ControlValue::Int(200))
            .is_err());
        assert_eq!(backend.write_count(device.index), 0);
    }
}
