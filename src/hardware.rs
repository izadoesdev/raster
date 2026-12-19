use super::*;

const PINK: u32 = 0xff8eac;
const AMBER: u32 = 0xffb869;

// Each column represents one recorded interval. Never select across a gap.
pub(super) fn sample_at(slots: &[Option<usize>], x: f32) -> Option<usize> {
    let index = (x.clamp(0., 1.) * slots.len() as f32) as usize;
    slots
        .get(index.min(slots.len().checked_sub(1)?))
        .copied()
        .flatten()
}

fn panel() -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .flex_none()
        .px(px(13.))
        .py(px(9.))
        .rounded(px(7.))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(PANEL))
}

fn label(text: impl IntoElement) -> Div {
    caption(text, 12., SECONDARY)
}

fn thermal_color(state: &str) -> u32 {
    match state {
        "Nominal" => GREEN,
        "Fair" => 0xf7d379,
        "Serious" => AMBER,
        _ => 0xff837e,
    }
}

#[derive(Clone, Copy)]
enum Sensor {
    Cpu,
    Gpu,
    Fan(usize),
}

impl Sensor {
    fn read(self, report: &Report) -> Option<f32> {
        let temps = report.machine.hardware.celsius;
        match self {
            Self::Cpu => (temps[0] > 0.).then_some(temps[0]),
            Self::Gpu => (temps[1] > 0.).then_some(temps[1]),
            Self::Fan(i) => report.fans.get(i).copied().flatten(),
        }
    }

    fn legend(self) -> (String, u32) {
        match self {
            Self::Cpu => ("CPU".into(), BLUE),
            Self::Gpu => ("GPU".into(), PINK),
            Self::Fan(i) => (format!("Fan {}", i + 1), [GREEN, AMBER, BLUE, PINK][i % 4]),
        }
    }
}

struct Timeline<'a> {
    samples: Vec<Option<&'a Report>>,
    selected: Option<usize>,
}

impl<'a> Timeline<'a> {
    fn new(history: &'a History) -> Self {
        let slots = history.slots();
        let selected = history
            .selected
            .as_ref()
            .and_then(|point| slots.iter().position(|s| *s == Some(point.index)));
        let samples = slots
            .into_iter()
            .map(|i| i.map(|index| history.frames[index].as_ref()))
            .collect();
        Self { samples, selected }
    }

    fn plot(
        &self,
        id: &'static str,
        height: f32,
        cx: &Context<Raster>,
        draw: impl FnOnce(Bounds<Pixels>, Pixels, &mut Window) + 'static,
    ) -> Stateful<Div> {
        let drag = ChartDrag {
            metric: Column::Cpu,
            bounds: Rc::default(),
        };
        let rect = drag.bounds.clone();
        let n = self.samples.len().max(1);
        let selected = self.selected;
        div()
            .id(id)
            .h(px(height))
            .min_w_0()
            .cursor_crosshair()
            .on_click(cx.listener({
                let drag = drag.clone();
                move |v, _, window, cx| v.scrub(&drag, window, cx)
            }))
            .on_drag(drag, |_, _, _, cx| cx.new(|_| Empty))
            .child(
                canvas(
                    move |bounds, _, _| rect.set(bounds),
                    move |bounds, _, window, _| {
                        if bounds.size.width <= px(0.) || bounds.size.height < px(12.) {
                            return;
                        }
                        let step = bounds.size.width / n as f32;
                        window.paint_layer(bounds, |window| {
                            draw(bounds, step, window);
                            if let Some(index) = selected {
                                let x = bounds.left() + step * (index as f32 + 0.5);
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(x, bounds.top()),
                                        size(px(1.), bounds.size.height),
                                    ),
                                    rgba(0xffffffb0),
                                ));
                            }
                        })
                    },
                )
                .w_full()
                .h(px(height)),
            )
    }
}

impl Raster {
    fn core_map(
        &self,
        report: &Report,
        timeline: &Timeline,
        row: f32,
        compact: bool,
        cx: &Context<Self>,
    ) -> Div {
        let m = &report.machine;
        let h = &m.hardware;
        let mut cores = format!("{} cores", m.cores);
        if h.performance > 0 && h.efficiency > 0 {
            cores = if compact {
                format!("{}P + {}E", h.performance, h.efficiency)
            } else {
                format!(
                    "{} performance  ·  {} efficiency",
                    h.performance, h.efficiency
                )
            };
        }
        let mut title = format!("CPU  {}", m.chip());
        if let Some(load) = report.system.cpu {
            write!(title, "  {load:.1}%").unwrap();
        }
        let mut card = panel().child(
            line()
                .gap(px(7.))
                .child(self.icons.get("cpu", 16., BLUE))
                .child(caption(title.clone(), 13., TEXT).font_weight(FontWeight::MEDIUM))
                .child(div().flex_1())
                .child(label(cores.clone()))
                .child(readout(Some(format!("{title}, {cores}")))),
        );
        if !report.core_load.iter().any(Option::is_some) {
            return card;
        }
        let mut ids = div().flex().flex_col().w(px(25.));
        let mut values = div().flex().flex_col().items_end().w(px(40.));
        let mut spoken = String::from("Core activity");
        let mut loads = Vec::new();
        for (i, current) in report.core_load.iter().enumerate() {
            let Some(percent) = current else { continue };
            let index = i + 1;
            ids = ids.child(
                caption(index.to_string(), 10.5, SECONDARY)
                    .h(px(row))
                    .line_height(px(row)),
            );
            values = values.child(
                caption(format!("{percent:.0}%"), 10.5, TEXT)
                    .h(px(row))
                    .line_height(px(row)),
            );
            write!(spoken, ", {index} {percent:.0}%").unwrap();
            loads.push(
                timeline
                    .samples
                    .iter()
                    .map(|sample| sample.as_ref()?.core_load.get(i).copied().flatten())
                    .collect::<Vec<_>>(),
            );
        }
        let height = row * loads.len() as f32;
        let chart = timeline.plot("core-map", height, cx, move |bounds, step, window| {
            let base = Hsla::from(rgb(0x272c34));
            let bright = Hsla::from(rgb(BLUE));
            let width = (step - px(1.)).max(px(1.));
            for (i, series) in loads.iter().enumerate() {
                for (j, load) in series.iter().enumerate() {
                    let Some(load) = load else { continue };
                    let origin = point(
                        bounds.left() + step * j as f32,
                        bounds.top() + px(row * i as f32 + 1.),
                    );
                    let cell = Bounds::new(origin, size(width, px(row - 2.)));
                    window.paint_quad(
                        fill(cell, base.blend(bright.opacity(*load / 100.))).corner_radii(px(1.5)),
                    );
                }
            }
        });
        let mut axis = line()
            .justify_between()
            .pl(px(25.))
            .pr(px(40.))
            .text_size(px(10.5))
            .text_color(rgb(MUTED));
        if let Some(first) = self
            .history
            .frames
            .front()
            .and_then(|r| local_time(r.timestamp))
        {
            axis = axis.child(first);
        }
        if self.history.frames.len() > 1
            && let Some(last) = self
                .history
                .frames
                .back()
                .and_then(|r| local_time(r.timestamp))
        {
            axis = axis.child(last);
        }
        card = card.child(
            line()
                .h(px(height))
                .mt(px(9.))
                .child(readout(Some(spoken)))
                .child(ids)
                .child(chart.flex_1())
                .child(values),
        );
        card.child(axis.mt(px(5.)))
    }

    fn sensor_chart(
        &self,
        r: &Report,
        timeline: &Timeline,
        fans: bool,
        height: f32,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let (name, symbol, unit, sensors) = if fans {
            (
                "Fans",
                "fanblades",
                "rpm",
                (0..r.fans.len()).map(Sensor::Fan).collect::<Vec<_>>(),
            )
        } else {
            (
                if r.machine.hardware.celsius.iter().any(|&c| c > 0.) {
                    "Temperature"
                } else {
                    "Thermal state"
                },
                "thermometer",
                "°C",
                vec![Sensor::Cpu, Sensor::Gpu],
            )
        };
        let mut title = line()
            .gap(px(6.))
            .child(self.icons.get(symbol, 15., SECONDARY))
            .child(div().font_weight(FontWeight::MEDIUM).child(name))
            .child(div().flex_1());
        let mut legend = line().gap(px(16.)).flex_wrap();
        let mut spoken = name.to_string();
        let mut series = Vec::new();
        for sensor in sensors {
            let Some(value) = sensor.read(r) else {
                continue;
            };
            let (label_text, color) = sensor.legend();
            let text = format!("{value:.0} {unit}");
            write!(spoken, ", {label_text} {text}").unwrap();
            legend = legend.child(
                line()
                    .gap(px(5.))
                    .child(dot(color))
                    .child(label(label_text))
                    .child(text),
            );
            let values = timeline
                .samples
                .iter()
                .map(|sample| sensor.read(sample.as_ref()?))
                .collect::<Vec<_>>();
            series.push((color, values));
        }
        let mut states = Vec::new();
        if !fans && let Some(state) = r.machine.hardware.thermal() {
            title = title
                .child(dot(thermal_color(state)))
                .child(label(format!("macOS · {state}")));
            write!(spoken, ", macOS thermal state {state}").unwrap();
            states = timeline
                .samples
                .iter()
                .map(|sample| {
                    sample
                        .as_ref()?
                        .machine
                        .hardware
                        .thermal()
                        .map(thermal_color)
                })
                .collect();
        }
        if series.is_empty() && states.is_empty() {
            return None;
        }
        let mut card = panel()
            .flex_1()
            .min_w(px(240.))
            .child(readout(Some(spoken)))
            .child(title);
        if !series.is_empty() {
            card = card.child(legend.mt(px(6.)));
        }
        let selected = timeline.selected;
        let height = if series.is_empty() { 20. } else { height };
        let plot = timeline.plot(name, height, cx, move |bounds, step, window| {
            let strip = if series.is_empty() {
                bounds.size.height
            } else {
                px(2.)
            };
            for (i, state) in states.into_iter().enumerate() {
                if let Some(color) = state {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.left() + step * i as f32, bounds.bottom() - strip),
                            size(step, strip),
                        ),
                        rgb(color),
                    ));
                }
            }
            if series.is_empty() {
                return;
            }
            let mut low = f32::INFINITY;
            let mut high = f32::NEG_INFINITY;
            for value in series.iter().flat_map(|(_, v)| v.iter().flatten()) {
                low = low.min(*value);
                high = high.max(*value);
            }
            let range = (high - low).max(if fans { 100. } else { 6. });
            let offset = (range - (high - low)) / 2.;
            let h = bounds.size.height - px(12.);
            for j in 0..3 {
                let y = bounds.top() + px(3.) + h * (j as f32 / 2.);
                window.paint_quad(fill(
                    Bounds::new(point(bounds.left(), y), size(bounds.size.width, px(1.))),
                    rgb(0x2c2e33),
                ));
            }
            for (color, values) in series {
                let mut path = PathBuilder::stroke(px(1.75));
                let mut connected = false;
                for (i, value) in values.iter().enumerate() {
                    let Some(value) = value else {
                        connected = false;
                        continue;
                    };
                    let x = bounds.left() + step * (i as f32 + 0.5);
                    let y = bounds.top() + px(3.) + h * ((high - value + offset) / range);
                    let p = point(x, y);
                    if connected {
                        path.line_to(p);
                    } else {
                        path.move_to(p);
                    }
                    if selected.unwrap_or(values.len() - 1) == i
                        || (!connected && values.get(i + 1).is_none_or(Option::is_none))
                    {
                        window.paint_quad(
                            fill(
                                Bounds::new(point(x - px(2.5), y - px(2.5)), size(px(5.), px(5.))),
                                rgb(color),
                            )
                            .corner_radii(px(3.)),
                        );
                    }
                    connected = true;
                }
                if let Ok(line) = path.build() {
                    window.paint_path(line, rgb(color));
                }
            }
        });
        Some(card.child(plot.mt(px(9.)).w_full().flex_none()))
    }

    pub(super) fn hardware(
        &self,
        r: &Report,
        compact: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let m = &r.machine;
        let h = &m.hardware;
        let timeline = Timeline::new(&self.history);
        let height: f32 = window.viewport_size().height.into();
        let chart_height = if compact {
            64.
        } else {
            (height * 0.097).clamp(54., 120.)
        };
        let row = if compact {
            13.
        } else {
            ((height - 361. - chart_height) / r.core_load.len().max(1) as f32).clamp(13., 22.)
        };
        let mut charts = div()
            .flex()
            .gap(px(9.))
            .flex_none()
            .when(compact, |d| d.flex_col());
        for fans in [false, true] {
            if let Some(chart) = self.sensor_chart(r, &timeline, fans, chart_height, cx) {
                charts = charts.child(chart.when(compact, |d| d.flex_none()));
            }
        }
        let mut gpu = Vec::new();
        if let Some(name) = h.gpu_name() {
            gpu.push(name.to_owned());
        }
        if h.gpu_cores > 0 {
            gpu.push(format!("{} cores", h.gpu_cores));
        }
        if let Some(load) = r.system.gpu {
            gpu.push(format!("Total {load:.0}%"));
        }
        if h.renderer >= 0 {
            gpu.push(format!("Renderer {}%", h.renderer));
        }
        if h.tiler >= 0 {
            gpu.push(format!("Tiler {}%", h.tiler));
        }
        if h.gpu_memory < u64::MAX {
            gpu.push(format!("{:.2} GiB shared", h.gpu_memory as f64 / GIB));
        }
        let memory = vec![
            format!("{:.0} GiB total", m.ram as f64 / GIB),
            format!("{:.2} GiB wired", h.wired as f64 / GIB),
            format!("{:.2} GiB compressed", h.compressed as f64 / GIB),
        ];
        let mut battery = Vec::new();
        if let Some(source) = h.power() {
            battery.push(source.to_owned());
        }
        if h.cycles >= 0 {
            battery.push(format!("{} cycles", h.cycles));
        }
        let mut info = panel().py(px(3.));
        let has_gpu = !gpu.is_empty();
        for (title, symbol, color, fields) in [
            ("GPU", Column::Gpu.symbol(), PINK, gpu),
            (
                "Memory",
                Column::Memory.symbol(),
                Column::Memory.color(),
                memory,
            ),
            ("Battery", "bolt.fill", GREEN, battery),
        ] {
            if fields.is_empty() {
                continue;
            }
            let spoken = format!("{title}, {}", fields.join(", "));
            info = info.child(
                line()
                    .py(px(6.))
                    .gap(px(6.))
                    .when(title == "Battery" || (title == "Memory" && has_gpu), |d| {
                        d.border_t_1().border_color(rgb(BORDER))
                    })
                    .child(readout(Some(spoken)))
                    .child(self.icons.get(symbol, 15., color))
                    .child(
                        caption(title, 12., TEXT)
                            .font_weight(FontWeight::MEDIUM)
                            .w(px(61.)),
                    )
                    .child(
                        line()
                            .min_w_0()
                            .flex_1()
                            .flex_wrap()
                            .justify_end()
                            .gap_x(px(if compact { 12. } else { 22. }))
                            .gap_y(px(4.))
                            .children(fields.into_iter().map(label)),
                    ),
            );
        }
        div()
            .id("hardware-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(9.))
            .px(px(if compact { 10. } else { 14. }))
            .pb(px(10.))
            .child(self.core_map(r, &timeline, row, compact, cx))
            .child(charts)
            .child(info)
    }
}

#[cfg(test)]
mod tests {
    use super::{Sensor, sample_at};

    #[test]
    fn no_sensor_sample_has_no_hardware_readouts() {
        let r = crate::Sample::system(false).unwrap().report(None);
        let h = &r.machine.hardware;
        assert!(h.thermal().is_none() && h.power().is_none() && h.gpu_name().is_none());
        assert!(h.renderer < 0 && h.tiler < 0 && h.cycles < 0);
        for sensor in [Sensor::Cpu, Sensor::Gpu, Sensor::Fan(0)] {
            assert_eq!(sensor.read(&r), None);
        }
    }

    #[test]
    fn heatmap_hits_exact_bins_and_leaves_recording_gaps_blank() {
        let slots = [Some(0), Some(1), None, Some(2)];
        assert_eq!(sample_at(&[], 0.5), None);
        assert_eq!(sample_at(&slots, -0.5), Some(0));
        assert_eq!(sample_at(&slots, 0.249), Some(0));
        assert_eq!(sample_at(&slots, 0.25), Some(1));
        assert_eq!(sample_at(&slots, 0.625), None);
        assert_eq!(sample_at(&slots, 1.0), Some(2));
    }
}
