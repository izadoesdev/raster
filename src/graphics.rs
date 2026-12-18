use gpui::{prelude::*, *};
use image::{Frame, RgbaImage};
use std::{cell::RefCell, collections::HashMap, ffi::CString, sync::Arc};

unsafe extern "C" {
    fn raster_icon(key: *const libc::c_char, pixels: *mut u8, side: i32) -> bool;
    fn raster_readout(value: *const libc::c_char, x: f64, y: f64, width: f64, height: f64);
}

// Feed AppKit the same labels and on-screen bounds GPUI actually painted.
pub fn readout(value: Option<String>) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, _, _| {
            let value = value.map(|s| CString::new(s).unwrap_or_default());
            unsafe {
                raster_readout(
                    value.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                    bounds.left().into(),
                    bounds.top().into(),
                    bounds.size.width.into(),
                    bounds.size.height.into(),
                );
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[derive(Default)]
pub struct Icons(RefCell<HashMap<(String, u32), Arc<RenderImage>>>);

impl Icons {
    pub fn get(&self, key: &str, side: f32, tint: u32) -> Div {
        let mut cache = self.0.borrow_mut();
        let image = cache.entry((key.to_string(), tint)).or_insert_with(|| {
            let mut pixels = RgbaImage::new(64, 64);
            if let Ok(name) = CString::new(key) {
                // AppKit draws synchronously on the UI thread into this 64x64 BGRA buffer.
                unsafe {
                    raster_icon(name.as_ptr(), pixels.as_mut_ptr(), 64);
                }
            }
            if tint != 0 {
                for p in pixels.pixels_mut() {
                    p.0 = [tint as u8, (tint >> 8) as u8, (tint >> 16) as u8, p.0[3]];
                }
            }
            Arc::new(RenderImage::new([Frame::new(pixels)]))
        });
        div()
            .flex_none()
            .size(px(side))
            .child(img(image.clone()).size_full())
    }
}

pub fn shadow() -> Vec<BoxShadow> {
    vec![
        BoxShadow {
            color: rgba(0x00000055).into(),
            offset: point(px(0.), px(1.)),
            blur_radius: px(2.),
            spread_radius: px(0.),
        },
        BoxShadow {
            color: rgba(0x00000038).into(),
            offset: point(px(0.), px(4.)),
            blur_radius: px(10.),
            spread_radius: px(-3.),
        },
    ]
}

pub fn graph(samples: Vec<Option<f32>>, ceiling: f32, color: u32) -> impl IntoElement {
    const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let cols = (f32::from(bounds.size.width) / 2.).ceil() as usize;
            let rows = (f32::from(bounds.size.height) / 2.) as usize;
            if rows < 2 || cols < 2 || samples.is_empty() {
                return;
            }
            let mut prev = None;
            for x in 0..cols {
                let t = x as f32 * (samples.len() - 1) as f32 / (cols - 1) as f32;
                let Some((a, b)) = samples[t.floor() as usize].zip(samples[t.ceil() as usize])
                else {
                    prev = None;
                    continue;
                };
                let height = ((a + (b - a) * t.fract()) / ceiling).clamp(0., 1.);
                let peak = (height * (rows - 1) as f32).round() as usize;
                let old = prev.replace(peak).unwrap_or(peak);
                let draw = |y: usize, n: usize, alpha: f32, window: &mut Window| {
                    let origin = point(
                        bounds.left() + px(x as f32 * 2.),
                        bounds.bottom() - px((y + n) as f32 * 2.),
                    );
                    window.paint_quad(fill(
                        Bounds::new(origin, size(px(2.), px(n as f32 * 2.))),
                        Hsla::from(rgb(color)).opacity(alpha),
                    ));
                };
                // A continuous two-point edge above an ordered, fading field of pixels.
                draw(old.min(peak), 1 + old.abs_diff(peak), 0.96, window);
                for y in 0..peak.min(old) {
                    let h = y as f32 / peak as f32;
                    if (BAYER[y % 4][x % 4] as f32 + 0.5) / 16. < 0.13 + h * h * 0.72 {
                        draw(y, 1, 0.20 + 0.58 * h, window);
                    }
                }
            }
        },
    )
    .w_full()
    .flex_1()
}
