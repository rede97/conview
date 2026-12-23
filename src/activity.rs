//! Display hints from the application, never authoritative process status.
use cpui::{Color, Frame, Rect};
use reconsole::{Activity, ActivityKind};
use std::fmt;

pub const IDLE: Activity = Activity {
    kind: ActivityKind::Idle,
    value: 0,
};

pub fn alert(current: Activity, previous: Activity, initial: bool) -> bool {
    use ActivityKind::*;
    !initial
        && current.kind != previous.kind
        && matches!(current.kind, Error | Success | Failure | Finished)
}

// Draw in the padding, never on terminal cells. The taskbar animates Busy;
// use a dashed rail here rather than waking an otherwise idle terminal.
pub fn paint(activity: Activity, frame: &mut Frame<'_>, rect: Rect) {
    use ActivityKind::*;
    let color = Color::hex(match activity.kind {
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
    if activity.kind == Busy {
        let mut x = rect.x;
        while x < rect.right() {
            frame.rect_clipped(Rect::new(x, y, 12., 3.), 0., color, rail);
            x += 20.;
        }
    } else {
        let width = match activity.kind {
            Progress | Error | Paused => rect.w * f32::from(activity.value) / 100.,
            _ => rect.w,
        };
        frame.rect(rail, color.alpha(0.18));
        if width > 0. {
            frame.rect(Rect::new(rect.x, y, width, 3.), color);
        }
    }
}

pub struct Label(pub Activity);

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ActivityKind::*;
        match self.0.kind {
            Idle => Ok(()),
            Progress => write!(f, "[{}%]  ", self.0.value),
            Error => write!(f, "[错误 {}%]  ", self.0.value),
            Busy => f.write_str("[进行中]  "),
            Paused => write!(f, "[暂停 {}%]  ", self.0.value),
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
        use ActivityKind::*;
        let error = Activity {
            kind: Error,
            value: 17,
        };
        assert!(!alert(error, IDLE, true));
        assert!(alert(error, IDLE, false));
        let next = Activity {
            kind: Error,
            value: 40,
        };
        assert!(!alert(next, error, false));
        let full = Activity {
            kind: Progress,
            value: 100,
        };
        assert!(!alert(full, IDLE, false));
        let done = Activity {
            kind: Success,
            value: 0,
        };
        assert!(alert(done, full, false));
        assert!(!alert(done, full, true));
    }
}
