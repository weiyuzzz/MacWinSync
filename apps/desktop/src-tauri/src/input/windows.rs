//! A dedicated, visible foreground window receives ordinary key messages
//! and foreground-only Raw Input. No global keyboard or mouse hooks.
use super::Ticket;
use macwinsync_core::input::{mac_key, Event, Pointer};
use std::{io, mem::size_of, ptr::null_mut, sync::atomic::Ordering, time::Duration};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::{Input::*, WindowsAndMessaging::*},
};

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: this thread owns the window and its mouse registration.
        unsafe {
            let remove = RAWINPUTDEVICE {
                usUsagePage: 1,
                usUsage: 2,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: null_mut(),
            };
            RegisterRawInputDevices(&remove, 1, size_of::<RAWINPUTDEVICE>() as u32);
            DestroyWindow(self.0);
        }
    }
}

// Raw Input reports relative motion but does not constrain the system
// pointer. Only own the clip while our visible control window has focus.
struct CursorGuard {
    restore: POINT,
    clip: RECT,
}

impl CursorGuard {
    fn acquire(window: &Window) -> io::Result<Self> {
        let mut restore = POINT::default();
        let mut bounds = RECT::default();
        // SAFETY: the window lives on this thread and both outputs are valid.
        unsafe {
            if GetCursorPos(&mut restore) == 0 || GetWindowRect(window.0, &mut bounds) == 0 {
                return Err(io::Error::last_os_error());
            }
            let x = (bounds.left + bounds.right) / 2;
            let y = (bounds.top + bounds.bottom) / 2;
            let clip = RECT {
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
            };
            if GetForegroundWindow() != window.0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if ClipCursor(&clip) == 0 {
                return Err(io::Error::last_os_error());
            }
            ShowCursor(0);
            SetCursor(null_mut());
            Ok(Self { restore, clip })
        }
    }

    fn owns_clip(&self) -> bool {
        let mut r = RECT::default();
        // SAFETY: r is a writable RECT for this call.
        (unsafe { GetClipCursor(&mut r) != 0 })
            && r.left == self.clip.left
            && r.top == self.clip.top
            && r.right == self.clip.right
            && r.bottom == self.clip.bottom
    }
}

impl Drop for CursorGuard {
    fn drop(&mut self) {
        // SAFETY: balance ShowCursor on the acquiring thread. Never remove a
        // replacement clip installed by a different foreground application.
        unsafe {
            if self.owns_clip() {
                ClipCursor(null_mut());
                SetCursorPos(self.restore.x, self.restore.y);
            }
            ShowCursor(1);
            SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
        }
    }
}

fn foreground() -> io::Result<Window> {
    let label: Vec<_> = "MacWinSync    •    Mac    |    F12  →  Windows\0"
        .encode_utf16()
        .collect();
    // SAFETY: system STATIC class, NUL-terminated text copied during creation.
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            windows_sys::w!("STATIC"),
            label.as_ptr(),
            WS_POPUP | WS_BORDER | WS_VISIBLE | 0x201, // SS_CENTER | SS_CENTERIMAGE
            (GetSystemMetrics(SM_CXSCREEN) - 340) / 2,
            24,
            340,
            44,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let window = Window(hwnd);
        SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Windows did not grant focus",
            ));
        }
        let mouse = RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: 2,
            dwFlags: RIDEV_NOLEGACY,
            hwndTarget: hwnd,
        };
        if RegisterRawInputDevices(&mouse, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(window)
    }
}

fn raw_mouse(msg: &MSG) -> Option<RAWMOUSE> {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: only called for WM_INPUT; check size and union tag first.
    unsafe {
        let n = GetRawInputData(
            msg.lParam as _,
            RID_INPUT,
            (&mut raw as *mut RAWINPUT).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        );
        if n != size_of::<RAWINPUT>() as u32 || raw.header.dwType != RIM_TYPEMOUSE {
            return None;
        }
        Some(raw.data.mouse)
    }
}

fn key(msg: &MSG) -> u8 {
    let extended = msg.lParam & (1 << 24) != 0;
    match msg.wParam as u8 {
        0x11 if extended => 0xa3,
        0x12 if extended => 0xa5,
        0x10 if (msg.lParam >> 16) & 255 == 0x36 => 0xa1,
        other => other,
    }
}

pub(super) fn capture(
    t: &Ticket,
    mut p: Pointer,
    tx: super::send::Outbox,
    log: impl Fn(&str),
) -> io::Result<()> {
    let send = |event| tx.send(event);
    // SAFETY: message processing stays on the creating thread. No input is
    // forwarded in local mode. All handles are released on every return path.
    unsafe {
        let width = GetSystemMetrics(SM_CXSCREEN);
        let height = GetSystemMetrics(SM_CYSCREEN);
        if width < 8 || height < 8 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let edge = if p.mac_left { 0 } else { width - 1 };
        let mut first = true;
        let mut armed = false;
        let mut reported_absolute = false;
        while t.valid() {
            if !first {
                let mut pos = POINT::default();
                let visible = GetCursorPos(&mut pos) != 0 && (0..height).contains(&pos.y);
                if visible && (2..width - 2).contains(&pos.x) {
                    armed = true;
                }
                if !visible || !armed || pos.x != edge {
                    std::thread::sleep(Duration::from_millis(12));
                    continue;
                }
                p.x = if p.mac_left { p.width - 3 } else { 2 };
                p.y = (i64::from(pos.y) * i64::from(p.height) / i64::from(height)) as u16;
            }
            armed = false;
            let window = match foreground() {
                Err(e) if !first && e.kind() == io::ErrorKind::PermissionDenied => {
                    log("Input on Windows: focus denied, move away from edge to retry");
                    continue;
                }
                result => result?,
            };
            first = false;
            let mut cursor = CursorGuard::acquire(&window)?;
            let mut crossed = false;
            let mut buttons = 0u8;
            send(Event::Enter(p.x, p.y))?;
            t.active.store(true, Ordering::Release);
            log("Input controlling Mac");
            'active: while t.valid() {
                if GetForegroundWindow() != window.0 || !cursor.owns_clip() {
                    break;
                }
                let mut msg = MSG::default();
                if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                    MsgWaitForMultipleObjectsEx(
                        0,
                        null_mut(),
                        30,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                    continue;
                }
                if msg.message == WM_QUIT || msg.message == WM_CLOSE {
                    t.stop();
                    return Ok(());
                }
                if GetForegroundWindow() != window.0 {
                    break;
                }
                if msg.hwnd != window.0 {
                    DispatchMessageW(&msg);
                    continue;
                }
                match msg.message {
                    WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                        let vk = key(&msg);
                        if vk == 0x7b {
                            log("Input stopped with F12");
                            t.stop();
                            return Ok(());
                        }
                        if mac_key(vk, true).is_some() {
                            send(Event::Key(
                                vk,
                                matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN),
                            ))?;
                        }
                    }
                    WM_INPUT => {
                        let mouse = raw_mouse(&msg);
                        DefWindowProcW(window.0, msg.message, msg.wParam, msg.lParam);
                        let Some(m) = mouse else { continue };
                        if m.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
                            if !reported_absolute {
                                log("Input ignored absolute pointing device");
                                reported_absolute = true;
                            }
                            continue;
                        }
                        let b = m.Anonymous.Anonymous;
                        let flags = u32::from(b.usButtonFlags);
                        if m.lLastX != 0 || m.lLastY != 0 {
                            let event =
                                p.advance(m.lLastX, m.lLastY, buttons != 0 || flags & 0x15 != 0);
                            if event == Event::Leave {
                                crossed = true;
                                break 'active;
                            }
                            send(event)?;
                        }
                        for i in 0..3 {
                            for down in [true, false] {
                                if flags & (1 << (2 * i + u8::from(!down))) != 0 {
                                    if down {
                                        buttons |= 1 << i;
                                    } else {
                                        buttons &= !(1 << i);
                                    }
                                    send(Event::Button(i, down))?;
                                }
                            }
                        }
                        let delta = b.usButtonData as i16;
                        if flags & RI_MOUSE_WHEEL != 0 {
                            send(Event::Wheel(0, delta))?
                        }
                        if flags & RI_MOUSE_HWHEEL != 0 {
                            send(Event::Wheel(delta, 0))?
                        }
                    }
                    _ => {
                        DispatchMessageW(&msg);
                    }
                }
            }
            t.active.store(false, Ordering::Release);
            if crossed {
                cursor.restore = POINT {
                    x: if p.mac_left { 4 } else { width - 5 },
                    y: (i64::from(p.y) * i64::from(height) / i64::from(p.height)) as i32,
                };
            }
            drop(cursor);
            drop(window);
            if t.valid() {
                send(Event::Leave)?;
                log(if crossed {
                    "Input returned to Windows at edge"
                } else {
                    "Input returned to Windows: focus or cursor confinement lost"
                });
            }
        }
    }
    Ok(())
}
