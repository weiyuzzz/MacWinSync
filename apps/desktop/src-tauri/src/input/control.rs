//! Capture exists only between a deliberate edge crossing and return/F12.
//! Local mode polls position and buttons, never keyboard events.
use super::*;
use macwinsync_core::input::{Event, Pointer};
use std::io;

pub(super) struct Forward<'a> {
    pub t: &'a Ticket,
    pub tx: &'a send::Outbox,
    pub p: &'a mut Pointer,
    prefs: &'a Sharing,
    buttons: u8,
    rem: [i64; 2],
    pub done: bool,
}
impl Forward<'_> {
    pub fn event(&mut self, event: Event) {
        if self.done || !self.t.valid() {
            self.done = true;
            return;
        }
        match event {
            Event::Key(0x7b, _) | Event::Stop => {
                self.t.stop();
                self.done = true;
                return;
            }
            Event::Button(i, down) => {
                if down {
                    self.buttons |= 1 << i
                } else {
                    self.buttons &= !(1 << i)
                }
            }
            Event::Leave => {
                self.done = true;
                return;
            }
            _ => {}
        }
        if self.tx.send(event).is_err() {
            self.done = true;
            self.t.interrupt()
        }
    }
    pub fn motion(&mut self, x: i32, y: i32) {
        let mut delta = [x, y];
        for (i, d) in delta.iter_mut().enumerate() {
            let total = *d as i64 * self.prefs.speed as i64 + self.rem[i];
            *d = (total / 100).clamp(-65535, 65535) as i32;
            self.rem[i] = total % 100;
        }
        let e = self
            .p
            .motion(self.prefs.side, delta[0], delta[1], self.buttons != 0);
        self.event(e)
    }
}

pub(super) fn capture(
    t: &Ticket,
    mut p: Pointer,
    tx: send::Outbox,
    prefs: &Sharing,
) -> io::Result<()> {
    let side = prefs.side;
    let mut since = None;
    let mut armed = false;
    let mut d = native::desktop();
    let mut last_display_check = Instant::now();
    while t.valid() {
        std::thread::sleep(Duration::from_millis(12));
        let Some((x, y)) = native::cursor() else {
            since = None;
            continue;
        };
        if last_display_check.elapsed() >= Duration::from_secs(1) {
            d = native::desktop();
            last_display_check = Instant::now();
        }
        let Some(f) = d.edge(side, x, y) else {
            since = None;
            armed = true;
            continue;
        };
        if !armed
            || since.get_or_insert_with(Instant::now).elapsed()
                < Duration::from_millis(prefs.dwell.into())
        {
            continue;
        }
        if !native::allowed() {
            armed = false;
            continue;
        }
        tx.send(p.enter(side, f))?;
        t.active.store(true, Ordering::Release);
        let mut forward = Forward {
            t,
            p: &mut p,
            tx: &tx,
            prefs,
            buttons: 0,
            rem: [0; 2],
            done: false,
        };
        let result = native::forward(&mut forward);
        t.active.store(false, Ordering::Release);
        native::warp(d.inset(side, p.fraction(side)));
        result?;
        if t.valid() {
            tx.send(Event::Leave)?
        }
        armed = false;
        since = None;
    }
    Ok(())
}
