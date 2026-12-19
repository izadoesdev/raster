use gpui::{prelude::*, *};
use image::{Frame, RgbaImage};
use std::{cell::RefCell, collections::HashMap, ffi::CString, sync::Arc, time::Instant};

#[repr(C)]
struct MenuProcess {
    pid: i32,
    start: u64,
    name: *const libc::c_char,
}

unsafe extern "C" {
    fn raster_process_action(
        name: *const libc::c_char,
        path: *const libc::c_char,
        members: *const MenuProcess,
        count: usize,
        expanded: bool,
        selection: bool,
        live: bool,
        shortcut: i32,
        x: f64,
        y: f64,
    ) -> bool;
    fn raster_process_shortcut(key: u8, shift: bool, option: bool) -> i32;
    pub fn raster_shortcuts();
    pub fn raster_settings();
    pub fn raster_split_network_columns() -> bool;
    pub fn raster_relative_network_graph() -> bool;
    pub fn raster_on_settings_change(callback: extern "C" fn());
    pub fn raster_minimize();
    pub fn raster_close_window() -> bool;
    pub fn raster_show_dashboard();
    fn raster_terminal_frame(x: f64, y: f64, width: f64, height: f64);
    fn raster_status(device: *const libc::c_char, summary: *const libc::c_char);
    pub fn raster_reduce_motion() -> bool;
    pub fn raster_dashboard_hidden() -> bool;
    pub fn raster_plot_slot(index: u32, fraction: f64) -> usize;
    pub fn raster_clear_plot(index: u32);
    fn raster_number(
        index: u32,
        text: *const libc::c_char,
        live: bool,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    );
    fn raster_plot(
        index: u32,
        rgb: u32,
        samples: *const f32,
        secondary_rgb: u32,
        secondary: *const f32,
        n: usize,
        tick: f64,
        live: bool,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    );
    fn raster_icon(key: *const libc::c_char, pixels: *mut u8, side: i32) -> bool;
    fn raster_readout(value: *const libc::c_char, x: f64, y: f64, width: f64, height: f64);
}

fn native_canvas(paint: impl FnOnce(f64, f64, f64, f64) + 'static) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, _, _, _| {
            paint(
                bounds.left().into(),
                bounds.top().into(),
                bounds.size.width.into(),
                bounds.size.height.into(),
            )
        },
    )
}

pub fn terminal() -> impl IntoElement {
    div()
        .flex_1()
        .min_h_0()
        .p(px(12.))
        .child(native_canvas(|x, y, w, h| unsafe { raster_terminal_frame(x, y, w, h) }).size_full())
}

pub enum ProcessAction {
    Menu(Point<Pixels>),
    Shortcut(i32),
}

impl ProcessAction {
    pub fn shortcut(key: &Keystroke) -> Option<Self> {
        let m = key.modifiers;
        if !m.platform || m.control || m.function {
            return None;
        }
        let key = match key.key.as_str() {
            "backspace" | "delete" => 8,
            s if s.len() == 1 => s.as_bytes()[0],
            _ => return None,
        };
        let tag = unsafe { raster_process_shortcut(key, m.shift, m.alt) };
        (tag != 0).then_some(Self::Shortcut(tag))
    }
}

pub fn process_action(
    group: &crate::stats::Group,
    child: Option<usize>,
    expanded: bool,
    processes: Vec<&crate::stats::Process>,
    local: bool,
    live: bool,
    action: ProcessAction,
) -> bool {
    let (position, shortcut) = match action {
        ProcessAction::Menu(position) => (position, 0),
        ProcessAction::Shortcut(tag) => (Point::default(), tag),
    };
    let Some(first) = processes.first() else {
        return false;
    };
    let full_group = child.is_none()
        && group.members.len() == processes.len()
        && processes
            .iter()
            .zip(&group.members)
            .all(|(a, b)| std::ptr::eq(*a, b));
    let selection = !full_group && processes.len() > 1;
    let (name, path) = if selection {
        (format!("{} selected", processes.len()), "")
    } else if full_group {
        (group.name().to_owned(), group.key.as_ref())
    } else {
        (first.name().to_owned(), first.path.as_ref())
    };
    let names: Vec<_> = processes
        .iter()
        .map(|p| CString::new(p.name()).unwrap_or_default())
        .collect();
    let members: Vec<_> = processes
        .iter()
        .zip(&names)
        .map(|(p, name)| MenuProcess {
            pid: p.pid,
            start: p.start,
            name: name.as_ptr(),
        })
        .collect();
    let name = CString::new(name).unwrap_or_default();
    // Remote names and PIDs must never be resolved on this Mac.
    let path = local.then(|| CString::new(path).unwrap_or_default());
    unsafe {
        raster_process_action(
            name.as_ptr(),
            path.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            members.as_ptr(),
            members.len(),
            expanded,
            selection,
            live,
            shortcut,
            position.x.into(),
            position.y.into(),
        )
    }
}

pub fn menu_status(device: &str, summary: &str) {
    let name = CString::new(device).unwrap_or_default();
    let brief = CString::new(summary).unwrap_or_default();
    unsafe { raster_status(name.as_ptr(), brief.as_ptr()) };
}

// Feed AppKit the same labels and on-screen bounds GPUI actually painted.
pub fn readout(value: Option<String>) -> impl IntoElement {
    native_canvas(move |x, y, w, h| {
        let value = value.map(|s| CString::new(s).unwrap_or_default());
        let text = value.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        unsafe { raster_readout(text, x, y, w, h) };
    })
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn load_icon(key: &str, tint: u32) -> Arc<RenderImage> {
    let mut pixels = RgbaImage::new(64, 64);
    if let Ok(name) = CString::new(key) {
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
}

// Launch Services can block on a bundle's filesystem. Load only file icons off-thread.
struct AppIcon;
impl Asset for AppIcon {
    type Source = Arc<str>;
    type Output = Arc<RenderImage>;

    #[expect(
        clippy::manual_async_fn,
        reason = "async fn captures the non-Send GPUI App reference"
    )]
    fn load(path: Arc<str>, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        async move { load_icon(&path, 0) }
    }
}

#[derive(Default)]
pub struct Icons(RefCell<HashMap<(SharedString, u32), Arc<RenderImage>>>);

impl Icons {
    pub fn app(&self, path: &Arc<str>, window: &mut Window, cx: &mut App) -> Div {
        match window.use_asset::<AppIcon>(path, cx) {
            Some(image) => Self::paint(image, 21.),
            None => self.get("app.dashed", 21., crate::MUTED),
        }
    }

    pub fn get(&self, key: impl Into<SharedString>, side: f32, tint: u32) -> Div {
        let image = self
            .0
            .borrow_mut()
            .entry((key.into(), tint))
            .or_insert_with_key(|(key, _)| load_icon(key.as_str(), tint))
            .clone();
        Self::paint(image, side)
    }

    fn paint(image: Arc<RenderImage>, side: f32) -> Div {
        // AppKit already decoded these pixels. Skip GPUI's file and URL image loaders.
        let icon = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                if let Err(error) = window.paint_image(bounds, Default::default(), image, 0, false)
                {
                    eprintln!("Raster icon: {error}");
                }
            },
        );
        div().flex_none().size(px(side)).child(icon.size_full())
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

struct Motion {
    from: f32,
    to: f32,
    start: Instant,
}

impl Motion {
    fn value(&self, now: Instant) -> f32 {
        let t = (now.duration_since(self.start).as_secs_f32() / 0.18).min(1.);
        self.to + (self.from - self.to) * (1. - t).powi(3)
    }

    fn update(&mut self, target: f32, animate: bool, now: Instant, limit: f32) -> f32 {
        if self.to != target {
            self.from = self.value(now).clamp(target - limit, target + limit);
            self.to = target;
            self.start = now;
        }
        if !animate || (self.from - target).abs() < 0.5 {
            self.from = target;
            return target;
        }
        // Stop repainting the table once a rank is within a fraction of a pixel.
        let value = self.value(now);
        if (value - target).abs() < 0.005 {
            target
        } else {
            value
        }
    }
}

// GPUI discards the state when the element scrolls offscreen.
pub fn tween(window: &mut Window, id: impl Into<ElementId>, target: f32, animate: bool) -> f32 {
    approach(window, id.into(), target, animate, f32::INFINITY)
}

pub fn rank_offset(window: &mut Window, index: usize, animate: bool) -> f32 {
    // Large reorders enter from the adjacent row, never across unrelated controls.
    approach(window, "rank".into(), index as f32, animate, 1.) - index as f32
}

fn approach(window: &mut Window, id: ElementId, target: f32, animate: bool, limit: f32) -> f32 {
    window.with_global_id(id, |id, window| {
        window.with_element_state(id, |state: Option<Motion>, window| {
            let now = Instant::now();
            let mut motion = state.unwrap_or(Motion {
                from: target,
                to: target,
                start: now,
            });
            let value = motion.update(target, animate, now, limit);
            if value != target {
                window.request_animation_frame();
            }
            (value, motion)
        })
    })
}

pub fn number(metric: crate::Column, text: String, compact: bool, live: bool) -> impl IntoElement {
    native_canvas(move |x, y, w, h| {
        let text = CString::new(text).unwrap_or_default();
        unsafe { raster_number(metric as u32 - 1, text.as_ptr(), live, x, y, w, h) };
    })
    .w_full()
    .h(px(if compact { 30. } else { 36. }))
    .flex_none()
}

pub fn meter(level: f32, color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            window.paint_layer(bounds, |window| {
                let off = Hsla::from(rgb(0x323337));
                let on = Hsla::from(rgb(color));
                for i in 0..10 {
                    let lit = (level - i as f32).clamp(0., 1.);
                    let x = bounds.left() + px(i as f32 * 3.);
                    let tint = off.blend(on.opacity(lit));
                    window.paint_quad(fill(
                        Bounds::new(point(x, bounds.top()), size(px(2.), bounds.size.height)),
                        tint,
                    ));
                }
            });
        },
    )
    .w(px(29.))
    .h(px(9.))
    .mr(px(6.))
    .flex_none()
}

pub fn graph(
    drag: crate::ChartDrag,
    samples: Vec<f32>,
    secondary: Option<(u32, Vec<f32>)>,
    tick: f64,
    live: bool,
    selected: Option<usize>,
    warnings: Vec<(usize, u32)>,
) -> impl IntoElement {
    debug_assert!(
        secondary
            .as_ref()
            .is_none_or(|(_, values)| values.len() == samples.len())
    );
    canvas(
        move |bounds, _, _| drag.bounds.set(bounds),
        move |bounds, _, window, _| {
            let (secondary_color, secondary_ptr) = secondary
                .as_ref()
                .filter(|(_, values)| values.len() == samples.len() && !values.is_empty())
                .map_or((0, std::ptr::null()), |(color, values)| {
                    (*color, values.as_ptr())
                });
            unsafe {
                raster_plot(
                    drag.metric as u32 - 1,
                    drag.metric.color(),
                    samples.as_ptr(),
                    secondary_color,
                    secondary_ptr,
                    samples.len(),
                    tick,
                    live,
                    bounds.left().into(),
                    bounds.top().into(),
                    bounds.size.width.into(),
                    bounds.size.height.into(),
                );
            }
            if bounds.size.width < px(6.) || bounds.size.height < px(6.) || samples.is_empty() {
                return;
            }
            let step = bounds.size.width / (samples.len() - 1).max(1) as f32;
            for (index, tint) in warnings {
                let x = bounds.left() + step * (index as f32 - 0.5);
                window.paint_quad(fill(
                    Bounds::new(
                        point(x, bounds.bottom() - px(2.)),
                        size(step.ceil(), px(2.)),
                    ),
                    rgb(tint),
                ));
            }
            if let Some(i) = selected {
                let x = (bounds.left() + step * i as f32)
                    .clamp(bounds.left() + px(2.), bounds.right() - px(2.));
                window.paint_quad(fill(
                    Bounds::new(point(x, bounds.top()), size(px(1.), bounds.size.height)),
                    rgba(0xffffffab),
                ));
                let paint_dot = |window: &mut Window, value: f32, color: u32| {
                    if value < 0. {
                        return;
                    }
                    let y = bounds.bottom() - (bounds.size.height - px(2.)) * value - px(1.);
                    let y = y.clamp(bounds.top() + px(3.), bounds.bottom() - px(3.));
                    window.paint_quad(
                        fill(
                            Bounds::new(point(x - px(2.5), y - px(3.)), size(px(6.), px(6.))),
                            rgb(color),
                        )
                        .corner_radii(px(3.)),
                    );
                };
                if let Some((color, values)) = secondary
                    .as_ref()
                    .filter(|(_, values)| values.len() == samples.len())
                {
                    paint_dot(window, values[i], *color);
                    paint_dot(window, samples[i], drag.metric.color());
                } else {
                    paint_dot(window, samples[i], 0xffffff);
                }
            }
        },
    )
    .w_full()
    .flex_1()
}

#[cfg(test)]
mod tests {
    use super::Motion;
    use std::time::{Duration, Instant};

    #[test]
    fn interrupted_motion_continues_from_the_visible_position_and_stops() {
        let start = Instant::now();
        let mut m = Motion {
            from: 0.,
            to: 0.,
            start,
        };
        let at = |ms| start + Duration::from_millis(ms);
        let track = f32::INFINITY;
        assert_eq!(m.update(40., true, at(0), track), 0.);
        let mid = m.value(at(60));
        assert!(mid > 0. && mid < 40.);
        assert!((m.update(90., true, at(60), track) - mid).abs() < 0.001);
        assert_eq!(m.value(at(240)), 90.);
        assert_eq!(m.update(2., true, at(300), 1.), 3.);
        assert_eq!(m.update(4., false, at(310), track), 4.);
        assert_eq!(m.update(4.1, true, at(320), track), 4.1);
        assert_eq!(m.update(6., true, at(400), 1.), 5.);
        assert_eq!(m.update(6., true, at(555), 1.), 6.);
    }
}
