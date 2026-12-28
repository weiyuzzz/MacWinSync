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
    input::{mac_key, windows_key, Event},
    protocol::Envelope,
    transport::send_envelope,
};
use std::io::{self, Write};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
}

pub(super) fn allowed() -> bool {
    check_access(false).is_ok()
}

pub(super) fn check_access(interactive: bool) -> Result<(), &'static str> {
    check_session()?;
    // Posting CGEvents and filtering with a default tap require PostEvent.
    // Never prompt on incoming requests, reconnects or heartbeats.
    if unsafe { CGPreflightPostEventAccess() } {
        return Ok(());
    }
    if interactive && unsafe { CGRequestPostEventAccess() } {
        return check_session();
    }
    let version = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
    Err(super::mac_permission_error(
        version.majorVersion,
        version.minorVersion,
    ))
}

fn native<T>(r: Result<T, ()>) -> io::Result<T> {
    r.map_err(|_| io::Error::other("Core Graphics event creation failed"))
}

pub(super) fn receive(
    local: &str,
    t: &Ticket,
    stream: &mut TlsServerStream,
    caps: u32,
) -> io::Result<()> {
    let screen = desktop();
    if !(8..=65535).contains(&screen.w) || !(8..=65535).contains(&screen.h) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (w, h) = (screen.w as u16, screen.h as u16);
    let mut sink = Sink {
        screen,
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
        stream,
        &Envelope::hello_caps(local, 0, macwinsync_core::now_ms(), caps),
    )
    .map_err(io::Error::other)?;
    stream.write_all(&[w.to_be_bytes(), h.to_be_bytes()].concat())?;
    stream.flush()?;
    let mut active = false;
    let mut heartbeat = Instant::now();
    while t.valid() {
        let event = Event::read(stream)?;
        if !t.valid() {
            break;
        }
        check_session()
            .map_err(|reason| io::Error::new(io::ErrorKind::PermissionDenied, reason))?;
        if heartbeat.elapsed() >= LINK_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "input heartbeat expired",
            ));
        }
        match event {
            Event::Stop => {
                t.stop();
                break;
            }
            Event::Ping => {
                let size = desktop();
                if !unsafe { CGPreflightPostEventAccess() } {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "PostEvent permission lost",
                    ));
                }
                if size != screen {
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
    screen: Desktop,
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
        self.point = CGPoint::new(
            x as f64 + self.screen.x as f64,
            y as f64 + self.screen.y as f64,
        );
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

use core_foundation::{
    base::TCFType,
    dictionary::{CFDictionary, CFDictionaryRef},
    runloop::{kCFRunLoopDefaultMode, CFRunLoop},
    string::CFString,
};
use core_graphics::event::{CGEventTap, CGEventTapOptions, CGEventTapPlacement, CallbackResult};
use macwinsync_core::input::Desktop;
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}
fn check_session() -> Result<(), &'static str> {
    unsafe {
        let ptr = CGSessionCopyCurrentDictionary();
        if ptr.is_null() {
            return Err("mac_session_unavailable");
        }
        let session =
            CFDictionary::<CFString, core_foundation::base::CFType>::wrap_under_create_rule(ptr);
        let locked = session
            .find(CFString::new("CGSSessionScreenIsLocked"))
            .is_some_and(|v| *v == core_foundation::boolean::CFBoolean::true_value().as_CFType());
        if locked {
            Err("mac_locked")
        } else {
            Ok(())
        }
    }
}
pub(super) fn desktop() -> Desktop {
    let mut bounds = CGDisplay::main().bounds();
    for id in CGDisplay::active_displays().unwrap_or_default() {
        let r = CGDisplay::new(id).bounds();
        let right = (bounds.origin.x + bounds.size.width).max(r.origin.x + r.size.width);
        let bottom = (bounds.origin.y + bounds.size.height).max(r.origin.y + r.size.height);
        bounds.origin.x = bounds.origin.x.min(r.origin.x);
        bounds.origin.y = bounds.origin.y.min(r.origin.y);
        bounds.size.width = right - bounds.origin.x;
        bounds.size.height = bottom - bounds.origin.y;
    }
    Desktop {
        x: bounds.origin.x as i32,
        y: bounds.origin.y as i32,
        w: bounds.size.width as i32,
        h: bounds.size.height as i32,
    }
}
pub(super) fn cursor() -> Option<(i32, i32)> {
    if (0..3).any(|b| unsafe { CGEventSourceButtonState(0, b) }) {
        return None;
    }
    let p = CGEvent::new(CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?)
        .ok()?
        .location();
    Some((p.x as i32, p.y as i32))
}
pub(super) fn warp((x, y): (i32, i32)) {
    let _ = CGDisplay::warp_mouse_cursor_position(CGPoint::new(x as f64, y as f64));
}

pub(super) fn forward(forward: &mut control::Forward<'_>) -> io::Result<()> {
    use Kind::*;
    let state = std::cell::RefCell::new(forward);
    let display = CGDisplay::main();
    let result = CGEventTap::with_enabled(
        CGEventTapLocation::Session,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        vec![
            MouseMoved,
            LeftMouseDragged,
            RightMouseDragged,
            OtherMouseDragged,
            LeftMouseDown,
            LeftMouseUp,
            RightMouseDown,
            RightMouseUp,
            OtherMouseDown,
            OtherMouseUp,
            ScrollWheel,
            KeyDown,
            KeyUp,
            FlagsChanged,
        ],
        |_, kind, e| {
            let mut f = state.borrow_mut();
            if f.done || !f.t.valid() {
                return CallbackResult::Keep;
            }
            let value = |field| e.get_integer_value_field(field) as i32;
            match kind {
                TapDisabledByTimeout | TapDisabledByUserInput => {
                    f.done = true;
                    return CallbackResult::Keep;
                }
                MouseMoved | LeftMouseDragged | RightMouseDragged | OtherMouseDragged => f.motion(
                    value(EventField::MOUSE_EVENT_DELTA_X),
                    value(EventField::MOUSE_EVENT_DELTA_Y),
                ),
                LeftMouseDown | LeftMouseUp => {
                    f.event(Event::Button(0, matches!(kind, LeftMouseDown)))
                }
                RightMouseDown | RightMouseUp => {
                    f.event(Event::Button(1, matches!(kind, RightMouseDown)))
                }
                OtherMouseDown | OtherMouseUp => {
                    f.event(Event::Button(2, matches!(kind, OtherMouseDown)))
                }
                ScrollWheel => {
                    let wheel =
                        |field| value(field).saturating_mul(120).clamp(-32767, 32767) as i16;
                    f.event(Event::Wheel(
                        -wheel(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
                        wheel(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
                    ))
                }
                KeyDown | KeyUp | FlagsChanged => {
                    let code = value(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                    if let Some(vk) = windows_key(code, f.t.swap) {
                        let down = if matches!(kind, FlagsChanged) {
                            let mask = match code {
                                54 | 55 => Flags::CGEventFlagCommand,
                                56 | 60 => Flags::CGEventFlagShift,
                                58 | 61 => Flags::CGEventFlagAlternate,
                                59 | 62 => Flags::CGEventFlagControl,
                                _ => return CallbackResult::Keep,
                            };
                            e.get_flags().contains(mask)
                        } else {
                            matches!(kind, KeyDown)
                        };
                        f.event(Event::Key(vk, down))
                    }
                }
                _ => return CallbackResult::Keep,
            }
            CallbackResult::Drop
        },
        || {
            let hidden = display.hide_cursor().is_ok();
            loop {
                {
                    let f = state.borrow();
                    if f.done || !f.t.valid() || !allowed() {
                        break;
                    }
                }
                CFRunLoop::run_in_mode(
                    unsafe { kCFRunLoopDefaultMode },
                    Duration::from_millis(20),
                    false,
                );
            }
            if hidden {
                let _ = display.show_cursor();
            }
        },
    );
    if result.is_err() {
        state.borrow().t.stop();
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
