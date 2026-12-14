use super::*;
use core_graphics::{
    display::CGDisplay,
    event::{
        CGEvent, CGEventFlags as Flags, CGEventTapLocation, CGEventType as Kind, CGMouseButton,
        EventField, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use macwinsync_core::{
    input::{mac_key, Event, INPUT_V1},
    protocol::Envelope,
    transport::send_envelope,
};
use std::io::{self, Write};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

pub(super) fn allowed() -> bool {
    // Only check existing consent. Never attempt to change system settings.
    unsafe { AXIsProcessTrusted() }
}

fn native<T>(r: Result<T, ()>) -> io::Result<T> {
    r.map_err(|_| io::Error::other("Core Graphics event creation failed"))
}

pub(super) fn receive(local: &str, t: &Ticket, mut stream: TlsServerStream) -> io::Result<()> {
    let screen = CGDisplay::main().bounds().size;
    let (w, h) = (screen.width as u16, screen.height as u16);
    let mut sink = Sink {
        source: native(CGEventSource::new(CGEventSourceStateID::Private))?,
        point: CGPoint::new(0., 0.),
        buttons: [false; 3],
        keys: [false; 128],
        last_click: None,
    };
    let socket = stream.get_ref();
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(LINK_TIMEOUT))?;
    socket.set_write_timeout(Some(Duration::from_secs(1)))?;
    send_envelope(
        &mut stream,
        &Envelope::hello_caps(local, 0, macwinsync_core::now_ms(), INPUT_V1),
    )
    .map_err(io::Error::other)?;
    stream.write_all(&[w.to_be_bytes(), h.to_be_bytes()].concat())?;
    stream.flush()?;
    let mut active = false;
    let mut heartbeat = Instant::now();
    while t.valid() {
        let event = Event::read(&mut stream)?;
        if !t.valid() {
            break;
        }
        if heartbeat.elapsed() >= LINK_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "input heartbeat expired",
            ));
        }
        match event {
            Event::Ping => {
                let size = CGDisplay::main().bounds().size;
                if !allowed() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Accessibility permission lost",
                    ));
                }
                if (size.width, size.height) != (screen.width, screen.height) {
                    return Err(io::Error::other("Mac display size changed"));
                }
                heartbeat = Instant::now();
                stream.write_all(&[1])?;
                stream.flush()?;
            }
            Event::Enter(x, y) if !active && x < w && y < h => {
                active = true;
                t.active.store(true, Ordering::Release);
                sink.move_to(x, y)?;
            }
            Event::Leave if active => {
                sink.release();
                active = false;
                t.active.store(false, Ordering::Release);
            }
            Event::Move(x, y) if active && x < w && y < h => sink.move_to(x, y)?,
            Event::Button(b, d) if active => sink.button(b as usize, d)?,
            Event::Key(k, d) if active => {
                sink.key(mac_key(k, t.swap).ok_or(io::ErrorKind::InvalidData)?, d)?
            }
            Event::Wheel(x, y) if active => {
                let scroll = native(CGEvent::new_scroll_event(
                    sink.source.clone(),
                    ScrollEventUnit::PIXEL,
                    2,
                    y as i32 / 3,
                    -(x as i32) / 3,
                    0,
                ))?;
                scroll.set_location(sink.point);
                sink.post(scroll);
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(())
}

struct Sink {
    source: CGEventSource,
    point: CGPoint,
    keys: [bool; 128],
    buttons: [bool; 3],
    last_click: Option<(usize, CGPoint, Instant, i64)>,
}

fn flags(keys: &[bool; 128]) -> Flags {
    let mut f = Flags::empty();
    for (l, r, mask) in [
        (55, 54, Flags::CGEventFlagCommand),
        (56, 60, Flags::CGEventFlagShift),
        (58, 61, Flags::CGEventFlagAlternate),
        (59, 62, Flags::CGEventFlagControl),
    ] {
        if keys[l] || keys[r] {
            f |= mask;
        }
    }
    f
}

const BUTTONS: [CGMouseButton; 3] = [
    CGMouseButton::Left,
    CGMouseButton::Right,
    CGMouseButton::Center,
];
impl Sink {
    fn post(&self, event: CGEvent) {
        event.set_flags(flags(&self.keys));
        event.post(CGEventTapLocation::HID);
    }
    fn key(&mut self, key: u16, down: bool) -> io::Result<()> {
        let held = &mut self.keys[key as usize];
        if !down && !*held {
            return Ok(());
        }
        let event = native(CGEvent::new_keyboard_event(self.source.clone(), key, down))?;
        if matches!(key, 54..=56 | 58..=62) {
            if *held == down {
                return Ok(());
            }
            event.set_type(Kind::FlagsChanged);
        } else if *held && down {
            event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
        }
        *held = down;
        self.post(event);
        Ok(())
    }
    fn move_to(&mut self, x: u16, y: u16) -> io::Result<()> {
        let (kind, b) = match self.buttons.iter().position(|&v| v) {
            Some(0) => (Kind::LeftMouseDragged, 0),
            Some(1) => (Kind::RightMouseDragged, 1),
            Some(_) => (Kind::OtherMouseDragged, 2),
            None => (Kind::MouseMoved, 0),
        };
        self.point = CGPoint::new(x as f64, y as f64);
        let e = native(CGEvent::new_mouse_event(
            self.source.clone(),
            kind,
            self.point,
            BUTTONS[b],
        ))?;
        self.post(e);
        Ok(())
    }
    fn button(&mut self, b: usize, down: bool) -> io::Result<()> {
        if self.buttons[b] == down {
            return Ok(());
        }
        let kinds = [
            [Kind::LeftMouseUp, Kind::LeftMouseDown],
            [Kind::RightMouseUp, Kind::RightMouseDown],
            [Kind::OtherMouseUp, Kind::OtherMouseDown],
        ];
        let e = native(CGEvent::new_mouse_event(
            self.source.clone(),
            kinds[b][down as usize],
            self.point,
            BUTTONS[b],
        ))?;
        if down {
            let count = match self.last_click {
                Some((last, p, time, n))
                    if b == last
                        && time.elapsed() < Duration::from_millis(400)
                        && (p.x - self.point.x).abs() < 4.
                        && (p.y - self.point.y).abs() < 4. =>
                {
                    n + 1
                }
                _ => 1,
            };
            self.last_click = Some((b, self.point, Instant::now(), count));
        }
        e.set_integer_value_field(
            EventField::MOUSE_EVENT_CLICK_STATE,
            self.last_click.map_or(1, |v| v.3),
        );
        self.buttons[b] = down;
        self.post(e);
        Ok(())
    }
    fn release(&mut self) {
        for b in 0..3 {
            if self.buttons[b] {
                let _ = self.button(b, false);
            }
        }
        for k in 0..128 {
            if self.keys[k] {
                let _ = self.key(k as u16, false);
            }
        }
        self.last_click = None;
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.release();
    }
}

#[test]
fn command_does_not_swallow_terminal_control() {
    let mut keys = [false; 128];
    keys[mac_key(0x11, true).unwrap() as usize] = true;
    assert_eq!(flags(&keys), Flags::CGEventFlagCommand);
    keys[55] = false;
    keys[mac_key(0xa3, true).unwrap() as usize] = true;
    assert_eq!(flags(&keys), Flags::CGEventFlagControl);
}
