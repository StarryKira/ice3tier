//! 菜单栏图标：三块冰，上面一块、下面两块，和 WebUI 的 favicon 一样的摆法。在程序里画成位图，不带图片文件。
//! 节点连上了是实心的，没连上是空心的。

/// 边长的像素数。菜单栏图标 18 点高，两倍像素在 Retina 屏上清楚。
pub const SIZE: u32 = 36;

/// 三块冰的左上角和边长、圆角、空心时的线宽，单位是像素。
const CUBES: [(f32, f32); 3] = [(11.0, 3.0), (3.0, 19.0), (19.0, 19.0)];
const SIDE: f32 = 14.0;
const RADIUS: f32 = 3.5;
const STROKE: f32 = 2.5;
/// 每个像素在每个方向上取几个点，算边缘的半透明。
const SAMPLES: u32 = 4;

/// RGBA，一行接一行，[`SIZE`]×[`SIZE`]。
pub fn rgba(filled: bool, color: [u8; 3]) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let mut hits = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                    if CUBES.iter().any(|&(left, top)| painted(px, py, left, top, filled)) {
                        hits += 1;
                    }
                }
            }
            let alpha = u8::try_from(hits * 255 / (SAMPLES * SAMPLES)).unwrap_or(u8::MAX);
            pixels.extend_from_slice(&[color[0], color[1], color[2], alpha]);
        }
    }
    pixels
}

/// 点 (px, py) 落在左上角是 (left, top) 的那块冰上：实心时在圆角方块里，空心时在方块里、不在往里缩了一圈的方块里。
fn painted(px: f32, py: f32, left: f32, top: f32, filled: bool) -> bool {
    let outer = inside(px, py, left, top, SIDE, RADIUS);
    outer && (filled || !inside(px, py, left + STROKE, top + STROKE, SIDE - 2.0 * STROKE, (RADIUS - STROKE).max(0.5)))
}

/// 圆角方块的有向距离不大于 0。
fn inside(px: f32, py: f32, left: f32, top: f32, side: f32, radius: f32) -> bool {
    let half = side / 2.0;
    let qx = (px - (left + half)).abs() - (half - radius);
    let qy = (py - (top + half)).abs() - (half - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
    outside <= 0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(pixels: &[u8], x: u32, y: u32) -> u8 {
        pixels[((y * SIZE + x) * 4 + 3) as usize]
    }

    #[test]
    fn filled_cubes_are_solid_and_hollow_ones_are_open_in_the_middle() {
        let filled = rgba(true, [0, 0, 0]);
        let hollow = rgba(false, [0, 0, 0]);
        assert_eq!(filled.len(), (SIZE * SIZE * 4) as usize);
        // 上面那块的中心。
        assert_eq!(alpha(&filled, 18, 10), 255);
        assert_eq!(alpha(&hollow, 18, 10), 0);
        // 上面那块的左边线上。
        assert_eq!(alpha(&hollow, 12, 10), 255);
        // 三块之间的空当、左上角都是透明的。
        assert_eq!(alpha(&filled, 18, 26), 0);
        assert_eq!(alpha(&filled, 0, 0), 0);
    }
}
