//! `UsbLink`: [`Dock`](crate::Dock) как транспорт для фермы.

use pcdock_core::input::{TouchPhase, TouchPoint};
use pcdock_core::link::{InputCmd, LinkError, PhoneLink};
use pcdock_core::packet::SetStream;
use pcdock_core::session::Event;

/// USB-связь поверх готового `Dock`: одна трубка, ретраи снаружи в воркере.
pub struct UsbLink {
    dock: crate::Dock,
}

impl UsbLink {
    pub fn new(config: pcdock_core::session::Config, settings: crate::Settings) -> Result<Self, String> {
        crate::Dock::new(config, settings).map(|dock| Self { dock }).map_err(|e| e.to_string())
    }
}

impl PhoneLink for UsbLink {
    fn is_connected(&self) -> bool {
        self.dock.is_connected()
    }

    fn connect(&mut self) -> Result<(), LinkError> {
        self.dock.connect().map_err(|e| classify_usb(&e))
    }

    fn poll(&mut self) -> Result<Vec<Event>, LinkError> {
        let mut events = self.dock.poll().map_err(|e| classify_usb(&e))?;
        for w in self.dock.take_warnings() {
            events.push(Event::Status(pcdock_core::packet::Status { code: 0, detail: w }));
        }
        Ok(events)
    }

    fn input(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        if releases_input(cmd) || matches!(cmd, InputCmd::DeviceEnable { on: true, .. }) {
            self.input_confirmed(cmd)
        } else {
            self.queue_input(cmd)
        }
    }

    fn input_confirmed(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        if matches!(cmd, InputCmd::RequestFrame | InputCmd::Wake | InputCmd::Command { .. } | InputCmd::SetStream { .. })
            && self.dock.session_ref().state() != pcdock_core::session::State::Active
        {
            return Err(LinkError::Fatal("сессия телефона ещё не готова".into()));
        }
        let registration = matches!(cmd, InputCmd::DeviceEnable { on: true, .. });
        let checkpoint = if releases_input(cmd) || registration {
            self.flush_confirmed(false)?;
            Some(self.dock.session_ref().input().clone())
        } else {
            None
        };
        self.queue_input(cmd)?;
        let result = self.flush_confirmed(matches!(cmd, InputCmd::DeviceEnable { .. }));
        if matches!(&result, Err(LinkError::Fatal(_))) && self.dock.is_connected() {
            if let Some(checkpoint) = checkpoint {
                self.dock.session().restore_input(checkpoint);
                if registration {
                    self.dock.reset_partial_write();
                    self.dock.abandon_phone();
                }
            }
        }
        result
    }

    fn shutdown(&mut self) {
        self.dock.shutdown();
    }
}

fn releases_input(cmd: &InputCmd) -> bool {
    matches!(
        cmd,
        InputCmd::Touch { phase: TouchPhase::Up | TouchPhase::Cancel, .. }
            | InputCmd::Key { down: false, .. }
            | InputCmd::MouseButton { down: false, .. }
            | InputCmd::DeviceEnable { on: false, .. }
            | InputCmd::ReleaseAll
    )
}

impl UsbLink {
    fn queue_input(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        let s = self.dock.session();
        let r = match cmd {
            InputCmd::DeviceEnable { kind, on } => {
                s.device_enable(*kind, *on).map_err(|e| e.to_string())
            }
            InputCmd::Touch { cid, phase, x, y, width, height, pressure } => {
                let mut pt = TouchPoint::new(*cid, *phase, *x, *y);
                pt.width = *width;
                pt.height = *height;
                pt.pressure = *pressure;
                s.touch(pt).map_err(|e| e.to_string())
            }
            InputCmd::CursorMoveAbs { x, y } => s.cursor_move_abs(*x, *y).map_err(|e| e.to_string()),
            InputCmd::CursorMoveRel { dx, dy } => s.cursor_move_rel(*dx, *dy).map_err(|e| e.to_string()),
            InputCmd::CursorResync => {
                s.cursor_resync();
                Ok(())
            }
            InputCmd::MouseButton { button, down } => {
                s.mouse_button(*button, *down).map_err(|e| e.to_string())
            }
            InputCmd::Scroll { ticks } => s.scroll(*ticks).map_err(|e| e.to_string()),
            InputCmd::ScrollH { ticks } => s.scroll_h(*ticks).map_err(|e| e.to_string()),
            InputCmd::Key { usage, down } => s.key(*usage, *down).map_err(|e| e.to_string()),
            InputCmd::ReleaseAll => {
                s.release_all().map_err(|e| e.to_string())
            }
            InputCmd::RequestFrame => {
                s.request_frame().map_err(|e| e.to_string())
            }
            InputCmd::Wake => {
                s.wake().map_err(|e| e.to_string())
            }
            InputCmd::Command { req, body } => {
                s.command(*req, body).map_err(|e| e.to_string())
            }
            InputCmd::SetStream { video, audio, max_fps } => {
                let st =
                    SetStream { video: *video, audio: *audio, max_fps: *max_fps, ..SetStream::default() };
                s.set_stream(st).map_err(|e| e.to_string())
            }
        };
        r.map_err(|e| LinkError::Fatal(e.to_string()))
    }

    fn flush_confirmed(&mut self, stop_on_rejection: bool) -> Result<(), LinkError> {
        let warnings = self.dock.warnings.len();
        if let Err(error) = self.dock.flush_with_control_ack(stop_on_rejection) {
            if matches!(error, crate::Error::IncompleteBulkWrite(_) | crate::Error::Usb(rusb::Error::Io)) {
                self.dock.reset_partial_write();
            }
            let classified = classify_usb(&error);
            if !matches!(classified, LinkError::Fatal(_)) {
                self.dock.abandon_phone();
            }
            return Err(classified);
        }
        if let Some(warning) = self.dock.warnings.get(warnings) {
            return Err(LinkError::Fatal(warning.clone()));
        }
        Ok(())
    }

}

fn classify_usb(e: &crate::Error) -> LinkError {
    match e {
        // Нет прав или драйвера: повторять бессмысленно, человеку нужно подсказать, что сделать.
        crate::Error::Usb(rusb::Error::Access | rusb::Error::NotSupported) => {
            LinkError::Blocked(pcdock_core::link::PhoneState::NeedsAccess, e.to_string())
        }
        crate::Error::Usb(_)
        | crate::Error::NoDevice
        | crate::Error::HandshakeTimeout
        | crate::Error::IncompleteBulkWrite(_) => LinkError::Gone(e.to_string()),
        _ => LinkError::Fatal(e.to_string()),
    }
}

/// Источник фактов о телефонах на USB для фермы. Серийник читается один раз на порт (для этого телефон
/// приходится открыть; на macOS это может мешать adb) и нужен, чтобы узнать тот же телефон по ADB.
pub struct UsbDiscovery {
    ctx: rusb::Context,
    vendor_ids: Vec<u16>,
    serials: std::collections::HashMap<(crate::UsbPort, u16, u16, u8), SerialProbe>,
    /// События подключения и отключения от libusb (если платформа их даёт).
    hotplug: Option<Hotplug>,
}

#[derive(Default)]
struct SerialProbe {
    serial: Option<String>,
    issue: Option<pcdock_core::link::Issue>,
    attempts: u8,
    next: Option<std::time::Instant>,
}

impl SerialProbe {
    fn update(
        &mut self,
        now: std::time::Instant,
        probe: impl FnOnce() -> (Option<String>, Option<pcdock_core::link::Issue>),
    ) {
        if self.serial.is_some()
            || (self.issue.is_none() && self.attempts >= 3)
            || self.next.is_some_and(|next| now < next)
        {
            return;
        }
        (self.serial, self.issue) = probe();
        self.attempts = if self.issue.is_some() { self.attempts } else { self.attempts + 1 };
        let delay = if self.issue.is_some() { 30 } else { 2 << self.attempts };
        self.next = Some(now + std::time::Duration::from_secs(delay));
    }
}

/// Подписка на события libusb. Поток обработки живёт, пока жива подписка.
struct Hotplug {
    changed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Держит регистрацию колбэка.
    _registration: rusb::Registration<rusb::Context>,
}

struct HotplugHandler {
    vendor_ids: Vec<u16>,
    changed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl HotplugHandler {
    fn note<T: rusb::UsbContext>(&self, device: &rusb::Device<T>) {
        if let Ok(desc) = device.device_descriptor() {
            if self.vendor_ids.contains(&desc.vendor_id()) {
                self.changed.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
}

impl<T: rusb::UsbContext> rusb::Hotplug<T> for HotplugHandler {
    fn device_arrived(&mut self, device: rusb::Device<T>) {
        self.note(&device);
    }

    fn device_left(&mut self, device: rusb::Device<T>) {
        self.note(&device);
    }
}

impl Drop for Hotplug {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl UsbDiscovery {
    pub fn new(vendor_ids: Vec<u16>) -> Result<Self, String> {
        use rusb::UsbContext;
        let ctx = rusb::Context::new().map_err(|e| e.to_string())?;
        let hotplug = if rusb::has_hotplug() {
            let changed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let handler = HotplugHandler { vendor_ids: vendor_ids.clone(), changed: changed.clone() };
            match rusb::HotplugBuilder::new().enumerate(false).register(&ctx, Box::new(handler)) {
                Ok(registration) => {
                    let (ctx2, stop2) = (ctx.clone(), stop.clone());
                    let thread = std::thread::Builder::new()
                        .name("usb-hotplug".into())
                        .spawn(move || {
                            while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                                let _ = ctx2.handle_events(Some(std::time::Duration::from_millis(250)));
                            }
                        })
                        .ok();
                    thread.map(|worker| Hotplug { changed, stop, thread: Some(worker), _registration: registration })
                }
                Err(_) => None,
            }
        } else {
            None
        };
        Ok(Self { ctx, vendor_ids, serials: Default::default(), hotplug })
    }

    pub fn try_scan(&mut self) -> Result<Vec<pcdock_core::link::Sighting>, crate::Error> {
        use pcdock_core::link::{Sighting, Transport};
        let found = crate::scan(&self.ctx, &self.vendor_ids)?;
        let key = |device: &rusb::Device<rusb::Context>, info: &crate::PhoneInfo| {
            (info.port.clone(), info.vid, info.pid, device.address())
        };
        let live: std::collections::HashSet<_> =
            found.iter().map(|(device, info)| key(device, info)).collect();
        self.serials.retain(|id, _| live.contains(id));
        let mut out = Vec::new();
        for (device, info) in &found {
            let entry = self.serials.entry(key(device, info)).or_default();
            entry.update(std::time::Instant::now(), || {
                crate::probe_serial(device, std::time::Duration::from_millis(200))
            });
            out.push(Sighting {
                transport: Transport::Usb,
                address: info.port.to_string(),
                serial: entry.serial.clone(),
                issue: entry.issue,
            });
        }
        Ok(out)
    }

    /// Работают ли события подключения (иначе остаётся только опрос по таймеру).
    pub fn has_hotplug(&self) -> bool {
        self.hotplug.is_some()
    }
}

impl pcdock_core::link::Discovery for UsbDiscovery {
    fn changed(&mut self) -> bool {
        self.hotplug.as_ref().is_some_and(|h| h.changed.swap(false, std::sync::atomic::Ordering::SeqCst))
    }

    fn scan(&mut self) -> Vec<pcdock_core::link::Sighting> {
        self.try_scan().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn usb_serial_probe_stops_after_three_failures_and_retries_permission_errors_later() {
        let start = Instant::now();
        let mut attempts = 0;
        let mut missing = SerialProbe::default();
        for second in 0..60 {
            missing.update(start + Duration::from_secs(second), || {
                attempts += 1;
                (None, None)
            });
        }
        assert_eq!(attempts, 3);
        let mut denied = SerialProbe::default();
        let issue = pcdock_core::link::Issue::NoAccess;
        denied.update(start, || (None, Some(issue)));
        denied.update(start + Duration::from_secs(1), || panic!("повтор слишком рано"));
        denied.update(start + Duration::from_secs(30), || (Some("SERIAL".into()), None));
        assert_eq!(denied.serial.as_deref(), Some("SERIAL"));
    }
}
