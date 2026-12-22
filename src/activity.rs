//! Display hints from the application, never authoritative process status.
use cpui::{Color, Frame, Rect};
use std::{fmt, io};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Kind {
    #[default]
    Idle,
    Progress,
    Error,
    Busy,
    Paused,
    Success,
    Failure,
    Finished,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Activity {
    pub kind: Kind,
    pub value: u8,
}

impl Activity {
    pub fn decode([kind, value, initial, reserved]: [u8; 4]) -> io::Result<(Self, bool)> {
        use Kind::*;
        let kind = match kind {
            0 => Idle,
            1 => Progress,
            2 => Error,
            3 => Busy,
            4 => Paused,
            5 => Success,
            6 => Failure,
            7 => Finished,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        if value > 100
            || initial > 1
            || reserved != 0
            || (matches!(kind, Idle | Success | Failure | Finished) && value != 0)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((Self { kind, value }, initial != 0))
    }

    pub fn alert(self, previous: Self, initial: bool) -> bool {
        use Kind::*;
        !initial
            && self.kind != previous.kind
            && matches!(self.kind, Error | Success | Failure | Finished)
    }

    // Draw in the padding, never on terminal cells. The taskbar animates Busy;
    // use a dashed rail here rather than waking an otherwise idle terminal.
    pub fn paint(self, frame: &mut Frame<'_>, rect: Rect) {
        use Kind::*;
        let color = Color::hex(match self.kind {
            Idle => return,
            Error | Failure => 0xf14c4c,
            Paused => 0xe5ad32,
            Success => 0x23d18b,
            _ => 0x3794ff,
        });
        let y = rect.bottom() - 3.;
        let rail = Rect::new(rect.x, y, rect.w, 3.);
        if !frame.damaged(rail) {
            return;
        }
        if self.kind == Busy {
            let mut x = rect.x;
            while x < rect.right() {
                frame.rect_clipped(Rect::new(x, y, 12., 3.), 0., color, rail);
                x += 20.;
            }
        } else {
            let width = match self.kind {
                Progress | Error | Paused => rect.w * f32::from(self.value) / 100.,
                _ => rect.w,
            };
            frame.rect(rail, color.alpha(0.18));
            if width > 0. {
                frame.rect(Rect::new(rect.x, y, width, 3.), color);
            }
        }
    }
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use Kind::*;
        match self.kind {
            Idle => Ok(()),
            Progress => write!(f, "[{}%]  ", self.value),
            Error => write!(f, "[错误 {}%]  ", self.value),
            Busy => f.write_str("[进行中]  "),
            Paused => write!(f, "[暂停 {}%]  ", self.value),
            Success => f.write_str("[成功]  "),
            Failure => f.write_str("[失败]  "),
            Finished => f.write_str("[已结束]  "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_and_repeated_error_percentages_do_not_flash() {
        let idle = Activity::default();
        let (error, initial) = Activity::decode([2, 17, 1, 0]).unwrap();
        assert!(!error.alert(idle, initial));
        assert!(error.alert(idle, false));
        let next = Activity::decode([2, 40, 0, 0]).unwrap().0;
        assert!(!next.alert(error, false));
        let full = Activity::decode([1, 100, 0, 0]).unwrap().0;
        assert!(!full.alert(idle, false));
        let done = Activity::decode([5, 0, 0, 0]).unwrap().0;
        assert!(done.alert(full, false));
        assert!(!done.alert(full, true));
    }
}
