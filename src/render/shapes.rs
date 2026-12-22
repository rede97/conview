// Adapted from Winc v0.1.970 (b16b828), crates/winc-app/src/view/terminal/.
// Copyright 2026 Chenyme and DEEIX AI. Apache-2.0, see ../../NOTICE and ../../LICENSE-Apache-2.0.
// grid.rs + powerline.rs: port the drawing calls to CPUI 0.4 and use local imports.
use cpui::{Color, Frame, Rect, Stroke};
use winc_pty::protocol::Underline;

/// 把方块元素（U+2580–259F）拆成矩形，依次交给 `part`；其他字符返回假。
///
/// 每个矩形是占格子的比例（左，上，右，下）和不透明度。浅、中、深阴影的不透明度取 Unicode 字符表
/// 标注的 25%、50%、75%。
fn block_parts(c: char, mut part: impl FnMut([f32; 4], f32)) -> bool {
    const UPPER_LEFT: [f32; 4] = [0.0, 0.0, 0.5, 0.5];
    const UPPER_RIGHT: [f32; 4] = [0.5, 0.0, 1.0, 0.5];
    const LOWER_LEFT: [f32; 4] = [0.0, 0.5, 0.5, 1.0];
    const LOWER_RIGHT: [f32; 4] = [0.5, 0.5, 1.0, 1.0];
    const FULL: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
    let eighths = |n: u32| n as f32 / 8.0;
    let code = u32::from(c);
    let quadrants: &[[f32; 4]] = match c {
        '\u{2580}' => &[[0.0, 0.0, 1.0, 0.5]],
        '\u{2581}'..='\u{2588}' => {
            part([0.0, 1.0 - eighths(code - 0x2580), 1.0, 1.0], 1.0);
            return true;
        }
        '\u{2589}'..='\u{258F}' => {
            part([0.0, 0.0, eighths(0x2590 - code), 1.0], 1.0);
            return true;
        }
        '\u{2590}' => &[[0.5, 0.0, 1.0, 1.0]],
        '\u{2591}'..='\u{2593}' => {
            part(FULL, (code - 0x2590) as f32 * 0.25);
            return true;
        }
        '\u{2594}' => &[[0.0, 0.0, 1.0, 0.125]],
        '\u{2595}' => &[[0.875, 0.0, 1.0, 1.0]],
        '\u{2596}' => &[LOWER_LEFT],
        '\u{2597}' => &[LOWER_RIGHT],
        '\u{2598}' => &[UPPER_LEFT],
        '\u{2599}' => &[UPPER_LEFT, LOWER_LEFT, LOWER_RIGHT],
        '\u{259A}' => &[UPPER_LEFT, LOWER_RIGHT],
        '\u{259B}' => &[UPPER_LEFT, UPPER_RIGHT, LOWER_LEFT],
        '\u{259C}' => &[UPPER_LEFT, UPPER_RIGHT, LOWER_RIGHT],
        '\u{259D}' => &[UPPER_RIGHT],
        '\u{259E}' => &[UPPER_RIGHT, LOWER_LEFT],
        '\u{259F}' => &[UPPER_RIGHT, LOWER_LEFT, LOWER_RIGHT],
        _ => return false,
    };
    for &quadrant in quadrants {
        part(quadrant, 1.0);
    }
    true
}

/// 在格子 `at` 内绘制方块元素 `c`，相邻格子之间没有缝隙；其他字符不绘制并返回假。
///
/// 字体的字形通常低于行高，直接绘制时上下两行之间会露出底色。
pub(super) fn draw_block_element(
    frame: &mut Frame<'_>,
    c: char,
    at: Rect,
    color: Color,
    clip: Rect,
) -> bool {
    block_parts(c, |[left, top, right, bottom], opacity| {
        let rect = Rect::new(
            at.x + left * at.w,
            at.y + top * at.h,
            (right - left) * at.w,
            (bottom - top) * at.h,
        );
        frame.rect_clipped(rect, 0.0, color.alpha(opacity), clip);
    })
}

/// 在 `x0..x1`（逻辑像素）、上沿为 `y` 处绘制样式为 `underline` 的下划线，线宽 1 逻辑像素。
///
/// 点线每 2 像素一点；虚线画 3 像素、空 2 像素；波浪线是周期 4 像素、高 2 像素的折线。
pub(super) fn draw_underline(
    frame: &mut Frame<'_>,
    underline: Underline,
    (x0, x1): (f32, f32),
    y: f32,
    color: Color,
    clip: Rect,
) {
    let line = |frame: &mut Frame<'_>, from: f32, to: f32, y: f32| {
        frame.rect_clipped(Rect::new(from, y, to.min(x1) - from, 1.0), 0.0, color, clip);
    };
    // 只画落在裁剪范围内的部分：一行可能很宽，点线、虚线逐段绘制。
    let start = x0.max(clip.x);
    let end = x1.min(clip.right());
    let steps = |period: f32| {
        let first = x0 + ((start - x0) / period).floor() * period;
        (0..)
            .map(move |i| first + i as f32 * period)
            .take_while(move |&x| x < end)
    };
    match underline {
        Underline::None => {}
        Underline::Single => line(frame, x0, x1, y),
        Underline::Double => {
            line(frame, x0, x1, y);
            line(frame, x0, x1, y + 2.0);
        }
        Underline::Dotted => steps(2.0).for_each(|x| line(frame, x, x + 1.0, y)),
        Underline::Dashed => steps(5.0).for_each(|x| line(frame, x, x + 3.0, y)),
        Underline::Curly => {
            let wave: Vec<Stroke> = steps(2.0)
                .map(|x| {
                    let up = ((x - x0) / 2.0).round() as i64 % 2 == 0;
                    let (a, b) = if up {
                        (y + 1.5, y - 0.5)
                    } else {
                        (y - 0.5, y + 1.5)
                    };
                    Stroke::Line(x, a, (x + 2.0).min(x1), b)
                })
                .collect();
            frame.stroke(&wave, 1.0, color, clip);
        }
    }
}

/// 细线分隔符的线宽（逻辑像素），与下划线相同。
const LINE: f32 = 1.0;

/// 细线的半圆拆成的线段数：16 段时相邻线段的夹角约 11°，在一个格子的大小下看不出折点。
const ARC_STEPS: usize = 16;

/// 实心分隔符每行像素取边界的次数：边缘的覆盖率取 4 处的平均，接近按面积计算的结果。
const SAMPLES: usize = 4;

/// 半圆在高度 `t`（0 为格子上沿，1 为下沿）处的宽度，按格子宽度的比例。
fn round(t: f32) -> f32 {
    (1.0 - (2.0 * t - 1.0).powi(2)).max(0.0).sqrt()
}

/// 返回实心分隔符 `c` 在高度 `t` 处填充的左右边界，按格子宽度的比例；其他字符返回 `None`。
fn filled_span(c: char, t: f32) -> Option<(f32, f32)> {
    let wedge = 1.0 - (2.0 * t - 1.0).abs();
    Some(match c {
        '\u{e0b0}' => (0.0, wedge),
        '\u{e0b2}' => (1.0 - wedge, 1.0),
        '\u{e0b4}' => (0.0, round(t)),
        '\u{e0b6}' => (1.0 - round(t), 1.0),
        '\u{e0b8}' => (0.0, t),
        '\u{e0ba}' => (1.0 - t, 1.0),
        '\u{e0bc}' => (0.0, 1.0 - t),
        '\u{e0be}' => (t, 1.0),
        _ => return None,
    })
}

/// 返回细线分隔符 `c` 的折线顶点（x，y），按格子的比例；其他字符返回 `None`。
fn outline(c: char) -> Option<Vec<(f32, f32)>> {
    let arc = |x: fn(f32) -> f32| {
        let steps = (0..=ARC_STEPS).map(|i| i as f32 / ARC_STEPS as f32);
        steps.map(|t| (x(round(t)), t)).collect()
    };
    Some(match c {
        '\u{e0b1}' => vec![(0.0, 0.0), (1.0, 0.5), (0.0, 1.0)],
        '\u{e0b3}' => vec![(1.0, 0.0), (0.0, 0.5), (1.0, 1.0)],
        '\u{e0b5}' => arc(|w| w),
        '\u{e0b7}' => arc(|w| 1.0 - w),
        '\u{e0b9}' | '\u{e0bf}' => vec![(0.0, 0.0), (1.0, 1.0)],
        '\u{e0bb}' | '\u{e0bd}' => vec![(1.0, 0.0), (0.0, 1.0)],
        _ => return None,
    })
}

/// 在格子 `at` 内绘制 Powerline 分隔符 `c`；其他字符不绘制并返回假。
///
/// 字体的字形通常低于行高，直接绘制时相邻格子的色块在分隔符的上下露出。
pub(super) fn draw_powerline(
    frame: &mut Frame<'_>,
    c: char,
    at: Rect,
    color: Color,
    clip: Rect,
) -> bool {
    if let Some(points) = outline(c) {
        let point = |(x, y): (f32, f32)| (at.x + x * at.w, at.y + y * at.h);
        let lines = points.windows(2).map(|pair| {
            let ((x0, y0), (x1, y1)) = (point(pair[0]), point(pair[1]));
            Stroke::Line(x0, y0, x1, y1)
        });
        let lines: Vec<Stroke> = lines.collect();
        frame.stroke(&lines, LINE, color, clip.intersect(at));
        return true;
    }
    if filled_span(c, 0.5).is_none() {
        return false;
    }
    // 逐行物理像素填充：整像素不透明，两端不足一个像素的部分按覆盖的比例。格子的四条边与
    // 色块一样各自取整到物理像素，平边与相邻的色块之间没有缝。
    let scale = frame.scale().max(1.0);
    let edge = |v: f32| (v * scale).round();
    let (x0, y0) = (edge(at.x), edge(at.y));
    let (width, rows) = (edge(at.right()) - x0, (edge(at.bottom()) - y0) as usize);
    for row in 0..rows {
        let (mut left, mut right) = (0.0, 0.0);
        for sample in 0..SAMPLES {
            let t = (row as f32 + (sample as f32 + 0.5) / SAMPLES as f32) / rows as f32;
            let (l, r) = filled_span(c, t).unwrap_or_default();
            left += l;
            right += r;
        }
        let (left, right) = (
            left * width / SAMPLES as f32,
            right * width / SAMPLES as f32,
        );
        let y = (y0 + row as f32) / scale;
        let mut fill = |from: f32, to: f32, opacity: f32| {
            if to > from && opacity > 0.0 {
                let rect = Rect::new((x0 + from) / scale, y, (to - from) / scale, 1.0 / scale);
                frame.rect_clipped(rect, 0.0, color.alpha(opacity), clip);
            }
        };
        let (inner_left, inner_right) = (left.ceil(), right.floor());
        if inner_left > inner_right {
            fill(left.floor(), left.floor() + 1.0, right - left);
        } else {
            fill(left.floor(), inner_left, inner_left - left);
            fill(inner_left, inner_right, 1.0);
            fill(inner_right, inner_right + 1.0, right - inner_right);
        }
    }
    true
}
