//! No focus window. Install the filters on the forwarding thread only while
//! the pointer is on the remote desktop. Never persist keystrokes.
use super::*;
use macwinsync_core::{
    input::{mac_key, Desktop, Event},
    protocol::Envelope,
    transport::send_envelope,
};
use std::{
    cell::RefCell,
    io::{self, Write},
    mem::size_of,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::POINT,
    System::StationsAndDesktops::*,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub(super) fn allowed() -> bool {
    unsafe {
        let h = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if h.is_null() {
            return false;
        }
        let mut name = [0u16; 64];
        let ok =
            GetUserObjectInformationW(h, UOI_NAME, name.as_mut_ptr().cast(), 128, null_mut()) != 0;
        CloseDesktop(h);
        ok && name[7] == 0
            && name[..7]
                .iter()
                .zip(b"default")
                .all(|(a, b)| *a <= 127 && (*a as u8).eq_ignore_ascii_case(b))
    }
}
pub(super) fn desktop() -> Desktop {
    unsafe {
        Desktop {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}
pub(super) fn cursor() -> Option<(i32, i32)> {
    unsafe {
        let mut pos = POINT::default();
        if GetCursorPos(&mut pos) == 0 || [1, 2, 4].iter().any(|k| GetAsyncKeyState(*k) < 0) {
            return None;
        }
        Some((pos.x, pos.y))
    }
}
pub(super) fn warp((x, y): (i32, i32)) {
    unsafe {
        SetCursorPos(x, y);
    }
}

#[derive(Default)]
struct ShiftTap {
    held: std::collections::BTreeSet<u8>,
    candidate: Option<(u8, u32)>,
}

impl ShiftTap {
    fn update(&mut self, vk: u8, down: bool, time: u32, buttons: u8) -> bool {
        if down {
            if self.held.insert(vk) {
                self.candidate =
                    (matches!(vk, 0x10 | 0xa0 | 0xa1) && self.held.len() == 1 && buttons == 0)
                        .then_some((vk, time));
            }
            false
        } else {
            self.held.remove(&vk);
            self.candidate.take().is_some_and(|(key, start)| {
                key == vk && buttons == 0 && time.wrapping_sub(start) <= 400
            })
        }
    }
}

#[test]
fn input_shift_tap() {
    let mut s = ShiftTap::default();
    for shift in [0x10, 0xa1] {
        assert!(!s.update(shift, true, 0, 0));
        assert!(s.update(shift, false, 100, 0));
        assert!(!s.update(shift, false, 101, 0));
        s.update(shift, true, 0, 0);
        s.update(65, true, 40, 0);
        s.update(65, false, 50, 0);
        assert!(!s.update(shift, false, 70, 0));
        s.update(shift, true, 0, 0);
        assert!(!s.update(shift, false, 500, 0));
        s.update(shift, true, 0, 1);
        assert!(!s.update(shift, false, 80, 0));
    }
}

enum Action {
    Event(Event),
    Motion(i32, i32),
}
#[derive(Default)]
struct Queue {
    items: Vec<Action>,
    anchor: (i32, i32),
    shift: ShiftTap,
    buttons: u8,
}
thread_local! {static QUEUE:RefCell<Queue>=RefCell::default();}
fn queue(f: impl FnOnce(&mut Queue)) {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        if q.items.len() > 256 {
            q.items.clear();
            q.items.push(Action::Event(Event::Stop));
        } else {
            f(&mut q)
        }
    });
}
unsafe extern "system" fn key(code: i32, msg: usize, data: isize) -> isize {
    if code < 0 {
        return CallNextHookEx(null_mut(), code, msg, data);
    }
    let k = &*(data as *const KBDLLHOOKSTRUCT);
    if k.flags & LLKHF_INJECTED != 0 {
        return CallNextHookEx(null_mut(), code, msg, data);
    }
    let vk = k.vkCode as u8;
    let down = matches!(msg as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
    queue(|q| {
        let tap = q.shift.update(vk, down, k.time, q.buttons);
        if vk == 0x7b || mac_key(vk, true).is_some() {
            q.items.push(Action::Event(Event::Key(vk, down)))
        }
        if tap {
            for (v, d) in [(0xa3, true), (32, true), (32, false), (0xa3, false)] {
                q.items.push(Action::Event(Event::Key(v, d)))
            }
        }
    });
    1
}
unsafe extern "system" fn mouse(code: i32, msg: usize, data: isize) -> isize {
    if code < 0 {
        return CallNextHookEx(null_mut(), code, msg, data);
    }
    let m = &*(data as *const MSLLHOOKSTRUCT);
    if m.flags & LLMHF_INJECTED != 0 {
        return CallNextHookEx(null_mut(), code, msg, data);
    }
    queue(|q| {
        let delta = (m.mouseData >> 16) as i16;
        let event = match msg as u32 {
            WM_MOUSEMOVE => {
                q.items
                    .push(Action::Motion(m.pt.x - q.anchor.0, m.pt.y - q.anchor.1));
                return;
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP => Event::Button(0, msg as u32 == WM_LBUTTONDOWN),
            WM_RBUTTONDOWN | WM_RBUTTONUP => Event::Button(1, msg as u32 == WM_RBUTTONDOWN),
            WM_MBUTTONDOWN | WM_MBUTTONUP => Event::Button(2, msg as u32 == WM_MBUTTONDOWN),
            WM_MOUSEWHEEL => Event::Wheel(0, delta),
            WM_MOUSEHWHEEL => Event::Wheel(delta, 0),
            _ => return,
        };
        if let Event::Button(i, d) = event {
            if d {
                q.buttons |= 1 << i
            } else {
                q.buttons &= !(1 << i)
            }
        }
        q.shift.candidate = None;
        q.items.push(Action::Event(event))
    });
    1
}
struct Hooks(HHOOK, HHOOK);
impl Drop for Hooks {
    fn drop(&mut self) {
        unsafe {
            UnhookWindowsHookEx(self.0);
            UnhookWindowsHookEx(self.1);
            QUEUE.with(|q| *q.borrow_mut() = Queue::default());
        }
    }
}
pub(super) fn forward(f: &mut control::Forward<'_>) -> io::Result<()> {
    unsafe {
        let anchor = (
            GetSystemMetrics(SM_CXSCREEN) / 2,
            GetSystemMetrics(SM_CYSCREEN) / 2,
        );
        warp(anchor);
        queue(|q| q.anchor = anchor);
        let hooks = Hooks(
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(key), null_mut(), 0),
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), null_mut(), 0),
        );
        if hooks.0.is_null() || hooks.1.is_null() {
            f.t.stop();
            return Err(io::Error::last_os_error());
        }
        let mut msg = MSG::default();
        while f.t.valid() && !f.done && allowed() {
            MsgWaitForMultipleObjectsEx(0, null_mut(), 25, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    f.t.stop();
                    break;
                }
                DispatchMessageW(&msg);
            }
            let batch = QUEUE.with(|q| std::mem::take(&mut q.borrow_mut().items));
            for a in batch {
                match a {
                    Action::Motion(x, y) => f.motion(x, y),
                    Action::Event(e) => f.event(e),
                }
            }
        }
    }
    Ok(())
}

fn inject(input: INPUT) -> io::Result<()> {
    if unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) } != 1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[derive(Default)]
struct Sink {
    keys: std::collections::BTreeSet<u8>,
    buttons: [bool; 3],
}
impl Sink {
    fn apply(&mut self, e: Event) -> io::Result<()> {
        let mut input = INPUT::default();
        match e {
            Event::Key(k, down) => {
                if !down && !self.keys.contains(&k) {
                    return Ok(());
                }
                input.r#type = INPUT_KEYBOARD;
                let ext = if matches!(k, 0x21..=0x28 | 0x2e | 0x5b | 0x5c | 0xa3 | 0xa5) {
                    KEYEVENTF_EXTENDEDKEY
                } else {
                    0
                };
                input.Anonymous.ki = KEYBDINPUT {
                    wVk: k.into(),
                    dwFlags: ext | if down { 0 } else { KEYEVENTF_KEYUP },
                    ..Default::default()
                };
                inject(input)?;
                if down {
                    self.keys.insert(k);
                } else {
                    self.keys.remove(&k);
                }
            }
            Event::Button(i, d) => {
                let j = i as usize;
                if self.buttons[j] == d {
                    return Ok(());
                }
                input.Anonymous.mi = MOUSEINPUT {
                    dwFlags: if d {
                        [
                            MOUSEEVENTF_LEFTDOWN,
                            MOUSEEVENTF_RIGHTDOWN,
                            MOUSEEVENTF_MIDDLEDOWN,
                        ][j]
                    } else {
                        [
                            MOUSEEVENTF_LEFTUP,
                            MOUSEEVENTF_RIGHTUP,
                            MOUSEEVENTF_MIDDLEUP,
                        ][j]
                    },
                    ..Default::default()
                };
                inject(input)?;
                self.buttons[j] = d;
            }
            Event::Wheel(x, y) => {
                for (n, flag) in [(x, MOUSEEVENTF_HWHEEL), (y, MOUSEEVENTF_WHEEL)] {
                    if n != 0 {
                        input.Anonymous.mi = MOUSEINPUT {
                            dwFlags: flag,
                            mouseData: n as u32,
                            ..Default::default()
                        };
                        inject(input)?
                    }
                }
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    }
    fn release(&mut self) {
        for k in self.keys.clone() {
            let _ = self.apply(Event::Key(k, false));
        }
        for i in 0..3 {
            let _ = self.apply(Event::Button(i, false));
        }
    }
}
impl Drop for Sink {
    fn drop(&mut self) {
        self.release()
    }
}
pub(super) fn receive(
    local: &str,
    t: &Ticket,
    s: &mut TlsServerStream,
    caps: u32,
) -> io::Result<()> {
    let d = desktop();
    if !(8..=65535).contains(&d.w) || !(8..=65535).contains(&d.h) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut sink = Sink::default();
    s.get_ref().set_nodelay(true)?;
    s.get_ref().set_read_timeout(Some(LINK_TIMEOUT))?;
    s.get_ref()
        .set_write_timeout(Some(Duration::from_secs(1)))?;
    send_envelope(
        s,
        &Envelope::hello_caps(local, 0, macwinsync_core::now_ms(), caps),
    )
    .map_err(io::Error::other)?;
    s.write_all(&[(d.w as u16).to_be_bytes(), (d.h as u16).to_be_bytes()].concat())?;
    s.flush()?;
    let mut active = false;
    let mut pulse = Instant::now();
    while t.valid() {
        let event = Event::read(s)?;
        if !t.valid() {
            break;
        }
        if !allowed() || pulse.elapsed() > LINK_TIMEOUT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match event {
            Event::Stop => {
                t.stop();
                break;
            }
            Event::Ping => {
                if d != desktop() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                pulse = Instant::now();
                s.write_all(&[1])?;
                s.flush()?
            }
            Event::Leave if active => {
                sink.release();
                active = false;
            }
            Event::Enter(x, y) | Event::Move(x, y)
                if active == matches!(event, Event::Move(..))
                    && i32::from(x) < d.w
                    && i32::from(y) < d.h =>
            {
                active = true;
                warp((d.x + i32::from(x), d.y + i32::from(y)))
            }
            _ if active => sink.apply(event)?,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        t.active.store(active, Ordering::Release);
    }
    Ok(())
}
