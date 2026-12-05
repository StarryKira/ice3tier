//! 菜单栏图标：🧊，Noto Emoji 的那块冰（`assets/ice-cube.svg`，Apache-2.0，出处见 `assets/README.md`）。
//! 节点连上了是原来的颜色；没连上是灰的、淡一些。

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree};

const SVG: &[u8] = include_bytes!("../assets/ice-cube.svg");

/// 边长的像素数。macOS 上按两倍像素画成 18 点（菜单栏的图标一般这么高），Windows 上系统自己缩放通知区域的图标。
pub const SIZE: u32 = if cfg!(target_os = "macos") { 36 } else { 32 };

/// 每点几个像素：只有 macOS 用它。
pub const SCALE: f64 = 2.0;

/// RGBA（不是预乘过的），一行接一行，[`SIZE`]×[`SIZE`]。图片是编进程序的，解析不了只会是写程序的人的错。
pub fn rgba(connected: bool) -> Option<Vec<u8>> {
    let tree = Tree::from_data(SVG, &Options::default()).ok()?;
    let mut pixmap = Pixmap::new(SIZE, SIZE)?;
    let size = tree.size();
    let scale = SIZE as f32 / size.width().max(size.height());
    resvg::render(&tree, Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let mut pixels = Vec::with_capacity(pixmap.pixels().len() * 4);
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        let (red, green, blue, alpha) = (color.red(), color.green(), color.blue(), color.alpha());
        if connected {
            pixels.extend_from_slice(&[red, green, blue, alpha]);
        } else {
            // 按亮度变灰，透明度减半。
            let gray = u8::try_from((u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114) / 1000).unwrap_or(u8::MAX);
            pixels.extend_from_slice(&[gray, gray, gray, alpha / 2]);
        }
    }
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
        let at = ((y * SIZE + x) * 4) as usize;
        [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
    }

    #[test]
    fn the_cube_is_blue_when_connected_and_grey_and_fainter_when_not() {
        let connected = rgba(true).expect("编进程序的图片画得出来");
        let not = rgba(false).expect("编进程序的图片画得出来");
        assert_eq!(connected.len(), (SIZE * SIZE * 4) as usize);
        // 冰块中间偏左下，那里不透明，是蓝色的。
        let [red, green, blue, alpha] = pixel(&connected, SIZE * 2 / 5, SIZE * 3 / 5);
        assert!(alpha > 200 && blue > red, "{red} {green} {blue} {alpha}");
        let [r, g, b, a] = pixel(&not, SIZE * 2 / 5, SIZE * 3 / 5);
        assert!(r == g && g == b && a < alpha, "{r} {g} {b} {a}");
        // 角上是透明的。
        assert_eq!(pixel(&connected, SIZE - 1, 0)[3], 0);
    }
}
