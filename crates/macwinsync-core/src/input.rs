//! Fixed-size input frames carried only by a dedicated, authenticated TLS session.
//! The sender converts mouse deltas to absolute coordinates in Mac display points.
//! Adjacent moves may be superseded, never a button transition or a key release.
use std::io::{self, Read, Write};

use crate::protocol::CAP_PROBE_ONLY;

// An older peer responds as an ordinary probe and closes. Never publish a
// control connection as a clipboard/file socket, even during version skew.
pub const INPUT_V1: u32 = CAP_PROBE_ONLY | 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Ping,
    Enter(u16, u16),
    Move(u16, u16),
    Button(u8, bool),
    Wheel(i16, i16),
    Key(u8, bool),
    Leave,
    Stop,
}

impl Event {
    pub fn write(self, out: &mut impl Write) -> io::Result<()> {
        let (tag, x, y) = match self {
            Self::Ping => (0, 0, 0),
            Self::Enter(x, y) => (1, x, y),
            Self::Move(x, y) => (2, x, y),
            Self::Button(b, d) => (3, b as u16, d as u16),
            Self::Wheel(x, y) => (4, x as u16, y as u16),
            Self::Key(k, d) => (5, k as u16, d as u16),
            Self::Stop => (7, 0, 0),
            Self::Leave => (6, 0, 0),
        };
        let [a, b] = x.to_be_bytes();
        let [c, d] = y.to_be_bytes();
        out.write_all(&[tag, a, b, c, d])
    }

    pub fn read(input: &mut impl Read) -> io::Result<Self> {
        let mut bytes = [0; 5];
        input.read_exact(&mut bytes)?;
        let [tag, a, b, c, d] = bytes;
        let x = u16::from_be_bytes([a, b]);
        let y = u16::from_be_bytes([c, d]);
        Ok(match (tag, x, y) {
            (0, 0, 0) => Self::Ping,
            (1, _, _) => Self::Enter(x, y),
            (2, _, _) => Self::Move(x, y),
            (3, 0..=2, 0..=1) => Self::Button(b, d != 0),
            (4, _, _) => Self::Wheel(x as i16, y as i16),
            (5, 0..=255, 0..=1) if mac_key(b, true).is_some() => Self::Key(b, d != 0),
            (7, 0, 0) => Self::Stop,
            (6, 0, 0) => Self::Leave,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        })
    }
}

/// Win32 virtual keys to ANSI Mac virtual keys. Use right Ctrl for terminal
/// signals even when Windows reserves the Windows key for shell commands.
pub fn mac_key(vk: u8, swap: bool) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7, 16,
        6,
    ];
    const DIGITS: [u16; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];
    const FUNCTION: [u16; 11] = [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103];
    Some(match vk {
        b'A'..=b'Z' => LETTERS[(vk - b'A') as usize],
        b'0'..=b'9' => DIGITS[(vk - b'0') as usize],
        0x70..=0x7a => FUNCTION[(vk - 0x70) as usize], // F12 reserved for exit
        0x08 => 51,
        0x09 => 48,
        0x0d => 36,
        0x1b => 53,
        0x20 => 49,
        0x21 => 116,
        0x22 => 121,
        0x23 => 119,
        0x24 => 115,
        0x25 => 123,
        0x26 => 126,
        0x27 => 124,
        0x28 => 125,
        0x2e => 117,
        0x10 | 0xa0 => 56,
        0xa1 => 60,
        0x11 | 0xa2 => {
            if swap {
                55
            } else {
                59
            }
        }
        0xa3 => 62,
        0x5b => {
            if swap {
                59
            } else {
                55
            }
        }
        0x5c => {
            if swap {
                59
            } else {
                54
            }
        }
        0x12 | 0xa4 => 58,
        0xa5 => 61,
        0xba => 41,
        0xbb => 24,
        0xbc => 43,
        0xbd => 27,
        0xbe => 47,
        0xbf => 44,
        0xc0 => 50,
        0xdb => 33,
        0xdc => 42,
        0xdd => 30,
        0xde => 39,
        0x60..=0x69 => [82, 83, 84, 85, 86, 87, 88, 89, 91, 92][(vk - 0x60) as usize],
        0x6a => 67,
        0x6b => 69,
        0x6d => 78,
        0x6e => 65,
        0x6f => 75,
        _ => return None,
    })
}

/// Mac capture uses the same mapping preference as Mac playback.
/// F12 is consumed locally by the controller. Right Command has no
/// inverse in the swapped mac_key table, so map it explicitly.
pub fn windows_key(code: u16, swap: bool) -> Option<u8> {
    match code {
        111 => Some(0x7b),
        54 if swap => Some(0xa3),
        _ => (0..=255u8).find(|v| mac_key(*v, swap) == Some(code)),
    }
}

#[derive(Debug)]
pub struct Pointer {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub mac_left: bool,
}

impl Pointer {
    /// Return to Windows only when crossing the shared edge without dragging.
    pub fn advance(&mut self, dx: i32, dy: i32, drag: bool) -> Event {
        let x = i32::from(self.x).saturating_add(dx);
        let y = i32::from(self.y).saturating_add(dy);
        self.x = x.clamp(0, i32::from(self.width.saturating_sub(1))) as u16;
        self.y = y.clamp(0, i32::from(self.height.saturating_sub(1))) as u16;
        if !drag
            && if self.mac_left {
                x >= i32::from(self.width)
            } else {
                x < 0
            }
        {
            Event::Leave
        } else {
            Event::Move(self.x, self.y)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_frames() {
        for event in [
            Event::Enter(0, 500),
            Event::Key(0x11, true),
            Event::Key(b'C', false),
            Event::Wheel(-120, 240),
            Event::Button(2, false),
            Event::Move(3000, 2000),
            Event::Ping,
            Event::Leave,
            Event::Stop,
        ] {
            let mut bytes = vec![];
            event.write(&mut bytes).unwrap();
            assert_eq!(bytes.len(), 5);
            assert_eq!(Event::read(&mut &bytes[..]).unwrap(), event);
            assert!(Event::read(&mut &bytes[..4]).is_err());
        }
        for bytes in [
            [5, 0, 0x7b, 1, 0],
            [3, 0, 3, 0, 1],
            [5, 0, 0x41, 0, 2],
            [99, 0, 0, 0, 0],
        ] {
            assert!(Event::read(&mut &bytes[..]).is_err());
        }
    }
    #[test]
    fn shortcuts() {
        assert_eq!(mac_key(0x11, true), Some(55));
        assert_eq!(mac_key(0x11, false), Some(59));
        assert_eq!(mac_key(0xa3, true), Some(62));
        assert_eq!(mac_key(0x5b, true), Some(59));
        assert_eq!(mac_key(b'C', true), Some(8));
        assert_eq!(mac_key(b'V', true), Some(9));
        assert_eq!(mac_key(0x7b, true), None);
    }
    #[test]
    fn shortcuts_work_in_both_directions() {
        for swap in [false, true] {
            for vk in [b'C', b'V', b'Z', 0x11, 0x5b, 0xa3, 0x12] {
                assert_eq!(windows_key(mac_key(vk, swap).unwrap(), swap), Some(vk));
            }
            assert_eq!(windows_key(111, swap), Some(0x7b));
        }
        assert_eq!(windows_key(55, true), Some(0x11));
        assert_eq!(windows_key(54, true), Some(0xa3));
        assert_eq!(windows_key(54, false), Some(0x5c));
    }

    #[test]
    fn edge_and_drag() {
        let mut p = Pointer {
            x: 0,
            y: 20,
            width: 100,
            height: 60,
            mac_left: false,
        };
        assert_eq!(p.advance(-2, 50, true), Event::Move(0, 59));
        assert_eq!(p.advance(-1, 0, false), Event::Leave);
        p.mac_left = true;
        assert_eq!(p.advance(-1, -80, false), Event::Move(0, 0));
        assert_eq!(p.advance(100, 1, false), Event::Leave);
    }
}

/// Virtual desktop coordinates, including monitors left of or above the primary.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Desktop {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
impl Desktop {
    /// 0 right, 1 left, 2 above, 3 below.
    pub fn edge(self, side: u8, x: i32, y: i32) -> Option<f64> {
        let (x, y) = (x - self.x, y - self.y);
        if !(0..self.w).contains(&x) || !(0..self.h).contains(&y) {
            return None;
        }
        match side {
            0 if x == self.w - 1 => Some(y as f64 / self.h as f64),
            1 if x == 0 => Some(y as f64 / self.h as f64),
            2 if y == 0 => Some(x as f64 / self.w as f64),
            3 if y == self.h - 1 => Some(x as f64 / self.w as f64),
            _ => None,
        }
    }
    pub fn inset(self, side: u8, f: f64) -> (i32, i32) {
        let f = f.clamp(0., 0.999999);
        let (x, y) = match side {
            0 => (self.w - 5, (self.h as f64 * f) as i32),
            1 => (4, (self.h as f64 * f) as i32),
            2 => ((self.w as f64 * f) as i32, 4),
            _ => ((self.w as f64 * f) as i32, self.h - 5),
        };
        (self.x + x, self.y + y)
    }
}
impl Pointer {
    pub fn enter(&mut self, side: u8, f: f64) -> Event {
        let (x, y) = Desktop {
            x: 0,
            y: 0,
            w: self.width.into(),
            h: self.height.into(),
        }
        .inset(side ^ 1, f);
        self.x = x as u16;
        self.y = y as u16;
        Event::Enter(self.x, self.y)
    }
    pub fn motion(&mut self, side: u8, dx: i32, dy: i32, drag: bool) -> Event {
        let y = i32::from(self.y).saturating_add(dy);
        self.mac_left = side == 1;
        let event = self.advance(dx, dy, drag || side >= 2);
        if !drag && ((side == 2 && y >= self.height.into()) || (side == 3 && y < 0)) {
            Event::Leave
        } else {
            event
        }
    }
    pub fn fraction(&self, side: u8) -> f64 {
        if side < 2 {
            self.y as f64 / self.height as f64
        } else {
            self.x as f64 / self.width as f64
        }
    }
}
#[test]
fn four_edges_with_negative_origin() {
    let d = Desktop {
        x: -1920,
        y: -200,
        w: 3840,
        h: 1280,
    };
    let mut p = Pointer {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
        mac_left: false,
    };
    for (side, x, y, dx, dy) in [
        (0, 1919, 440, -10, 0),
        (1, -1920, 440, 10, 0),
        (2, 0, -200, 0, 10),
        (3, 0, 1079, 0, -10),
    ] {
        let f = d.edge(side, x, y).unwrap();
        assert_eq!(f, 0.5);
        p.enter(side, f);
        assert_ne!(p.motion(side, dx, dy, true), Event::Leave);
        assert_eq!(p.motion(side, dx, dy, false), Event::Leave);
        assert_eq!(p.fraction(side), f);
    }
}
