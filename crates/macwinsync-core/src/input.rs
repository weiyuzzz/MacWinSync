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
