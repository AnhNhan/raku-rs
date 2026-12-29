//! Procedural 4×4-supersampled RGBA window icon matching `BrandMark` and `assets/rakuten-ui.svg`.
//!
//! Feeds `WindowAttributes::with_window_icon` across Wayland (`xdg_toplevel_icon_v1`),
//! X11 (`_NET_WM_ICON`), and Windows (`WM_SETICON`) with zero external image dependencies.

use dioxus_native::winit::icon::{Icon, RgbaIcon};

/// Rasterize the Rakuten RS squircle + tray + download-arrow mark at `size × size` (e.g. 64 or 128).
pub fn app_window_icon(size: u32) -> Option<Icon> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let inv = 128.0 / size as f32;
    // 4×4 subpixel grid in canonical 0..128 SVG space.
    const SUB: usize = 4;
    let sub_step = 1.0 / SUB as f32;

    for py in 0..size {
        for px in 0..size {
            let mut r_acc = 0.0f32;
            let mut g_acc = 0.0f32;
            let mut b_acc = 0.0f32;
            let mut a_acc = 0.0f32;

            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = (px as f32 + (sx as f32 + 0.5) * sub_step) * inv;
                    let y = (py as f32 + (sy as f32 + 0.5) * sub_step) * inv;
                    let (r, g, b, a) = sample_svg_space(x, y);
                    // Premultiply for proper anti-aliased edge blending.
                    r_acc += r * a;
                    g_acc += g * a;
                    b_acc += b * a;
                    a_acc += a;
                }
            }

            let samples = (SUB * SUB) as f32;
            let a = (a_acc / samples).clamp(0.0, 1.0);
            let (r, g, b) = if a > 1e-5 {
                (
                    (r_acc / a_acc).clamp(0.0, 1.0),
                    (g_acc / a_acc).clamp(0.0, 1.0),
                    (b_acc / a_acc).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };

            let idx = ((py * size + px) * 4) as usize;
            rgba[idx] = (r * 255.0).round() as u8;
            rgba[idx + 1] = (g * 255.0).round() as u8;
            rgba[idx + 2] = (b * 255.0).round() as u8;
            rgba[idx + 3] = (a * 255.0).round() as u8;
        }
    }

    RgbaIcon::new(rgba, size, size).ok().map(Icon::from)
}

/// Sample `(r, g, b, a)` in `0.0..=1.0` at `(x, y)` in the `0..128` SVG coordinate space.
fn sample_svg_space(x: f32, y: f32) -> (f32, f32, f32, f32) {
    // Superellipse squircle approximating `M 64 8 C 22 8 8 22 8 64 ...` (radius 56, exponent ~3.4).
    let dx = ((x - 64.0).abs() / 56.0).max(0.0);
    let dy = ((y - 64.0).abs() / 56.0).max(0.0);
    let squircle = dx.powf(3.4) + dy.powf(3.4);
    if squircle > 1.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // Diagonal crimson gradient from (12%, 6%) -> (88%, 94%).
    let gx = (x / 128.0 - 0.12) * 0.76 + (y / 128.0 - 0.06) * 0.88;
    let t = (gx / (0.76 * 0.76 + 0.88 * 0.88)).clamp(0.0, 1.0);
    let (mut r, mut g, mut b) = if t < 0.52 {
        let u = t / 0.52;
        lerp_rgb((0xe5, 0x38, 0x3b), (0xbf, 0x00, 0x00), u)
    } else {
        let u = (t - 0.52) / 0.48;
        lerp_rgb((0xbf, 0x00, 0x00), (0x85, 0x00, 0x00), u)
    };

    // Tray stroke (stroke_width = 10 -> radius 5.0):
    // Left wall (32,76)->(32,92), bottom (32,98)->(96,98) with rounded corners, right wall (96,76)->(96,92).
    let d_tray = dist_tray(x, y);
    if d_tray <= 5.0 {
        let (tr, tg, tb) = lerp_rgb((0xff, 0xff, 0xff), (0xff, 0xe5, 0xe5), (y - 70.0) / 35.0);
        r = tr;
        g = tg;
        b = tb;
    }

    // Download arrow stroke (stroke_width = 11 -> radius 5.5):
    // Shaft (64,28)->(64,74), chevron (45,56)->(64,76)->(83,56).
    let d_arrow = dist_seg(x, y, 64.0, 28.0, 64.0, 74.0)
        .min(dist_seg(x, y, 45.0, 56.0, 64.0, 76.0))
        .min(dist_seg(x, y, 64.0, 76.0, 83.0, 56.0));
    if d_arrow <= 5.5 {
        r = 1.0;
        g = 1.0;
        b = 1.0;
    }

    (r, g, b, 1.0)
}

fn dist_tray(x: f32, y: f32) -> f32 {
    // Tray U-shape with rounded bottom corners of radius 10 centered at (42, 90) and (86, 90).
    let left_vert = dist_seg(x, y, 32.0, 76.0, 32.0, 90.0);
    let right_vert = dist_seg(x, y, 96.0, 76.0, 96.0, 90.0);
    let bottom = dist_seg(x, y, 42.0, 100.0, 86.0, 100.0);
    let mut d = left_vert.min(right_vert).min(bottom);

    if x <= 42.0 && y >= 90.0 {
        let r = ((x - 42.0).hypot(y - 90.0) - 10.0).abs();
        d = d.min(r);
    }
    if x >= 86.0 && y >= 90.0 {
        let r = ((x - 86.0).hypot(y - 90.0) - 10.0).abs();
        d = d.min(r);
    }
    d
}

fn dist_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len2 = vx * vx + vy * vy;
    let t = if len2 > 0.0 {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - (ax + t * vx)).hypot(py - (ay + t * vy))
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (f32, f32, f32) {
    let t = t.clamp(0.0, 1.0);
    (
        (a.0 as f32 + (b.0 as f32 - a.0 as f32) * t) / 255.0,
        (a.1 as f32 + (b.1 as f32 - a.1 as f32) * t) / 255.0,
        (a.2 as f32 + (b.2 as f32 - a.2 as f32) * t) / 255.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_non_transparent_app_icon() {
        assert!(app_window_icon(64).is_some());
        let (_, _, _, center_a) = sample_svg_space(64.0, 64.0);
        assert_eq!(center_a, 1.0);
        let (_, _, _, corner_a) = sample_svg_space(1.0, 1.0);
        assert_eq!(corner_a, 0.0);
    }
}
