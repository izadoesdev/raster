use super::*;

const SIDEBAR: f32 = 181.;
const LEFT: f32 = 26.;
const RIGHT: f32 = 43.;
const AMBER: u32 = 0xffb869;

impl History {
    // Keep the newest reading at the right edge while the first minute fills.
    pub(super) fn hardware_slots(&self) -> Vec<Option<usize>> {
        let mut slots = self.slots();
        let padding = HISTORY.saturating_sub(slots.len());
        if padding > 0 {
            slots.resize(HISTORY, None);
            slots.rotate_right(padding);
        }
        slots
    }
}

// Each column represents one recorded interval. Never select across a gap.
pub(super) fn sample_at(slots: &[Option<usize>], x: f32) -> Option<usize> {
    let index = (x.clamp(0., 1.) * slots.len() as f32) as usize;
    slots
        .get(index.min(slots.len().checked_sub(1)?))
        .copied()
        .flatten()
}

fn track(compact: bool, summary: Div, plot: Div) -> Div {
    line()
        .flex_none()
        .py(px(10.))
        .when(compact, |d| d.flex_col().gap(px(9.)))
        .child(summary.flex_none().when(!compact, |d| d.w(px(SIDEBAR))))
        .child(
            plot.min_w_0()
                .when(compact, |d| d.w_full())
                .when(!compact, |d| d.flex_1()),
        )
}

fn heat(percent: f32) -> Hsla {
    let mid = Hsla::from(rgb(0x3889fa));
    if percent <= 45. {
        Hsla::from(rgb(0x202630)).blend(mid.opacity(percent / 45.))
    } else {
        mid.blend(Hsla::from(rgb(0xb0f5ff)).opacity((percent - 45.) / 55.))
    }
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
            Self::Gpu => ("GPU".into(), Column::Gpu.color()),
            Self::Fan(i) => (
                format!("Fan {}", i + 1),
                [GREEN, AMBER, BLUE, Column::Gpu.color()][i % 4],
            ),
        }
    }
}

struct Timeline<'a> {
    samples: Vec<Option<&'a Report>>,
    selected: Option<usize>,
}

impl<'a> Timeline<'a> {
    fn new(history: &'a History) -> Self {
        let slots = history.hardware_slots();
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

    fn axis(&self, compact: bool) -> Div {
        let mut axis = div()
            .relative()
            .h(px(20.))
            .flex_none()
            .ml(px(LEFT + if compact { 0. } else { SIDEBAR }))
            .mr(px(RIGHT));
        let n = self.samples.len();
        let ticks = if compact { 2 } else { 4 };
        for i in 0..=ticks {
            let index = i * (n - 1) / ticks;
            let Some(time) = self.samples[index].and_then(|r| local_time(r.timestamp)) else {
                continue;
            };
            axis = axis.child(
                caption(time, 10.5, MUTED)
                    .absolute()
                    .when(i == 0, |d| d.left_0())
                    .when(i == ticks, |d| d.right_0())
                    .when(i > 0 && i < ticks, |d| {
                        d.left(relative((index as f32 + 0.5) / n as f32))
                            .ml(px(-24.))
                    }),
            );
        }
        axis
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
        let n = self.samples.len();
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
    fn heading(&self, title: &'static str, icon: &'static str, color: u32) -> Div {
        line()
            .gap(px(6.))
            .child(self.icons.get(icon, 16., color))
            .child(caption(title, 13., TEXT).font_weight(FontWeight::SEMIBOLD))
    }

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
        let cores = if h.performance > 0 && h.efficiency > 0 {
            format!(
                "{} performance · {} efficiency",
                h.performance, h.efficiency
            )
        } else {
            format!("{} cores", m.cores)
        };
        let load = report.system.cpu.map(|v| format!("{v:.1}%"));
        let mut spoken = format!("CPU, {}, {cores}", m.chip());
        if let Some(value) = &load {
            write!(spoken, ", {value}").unwrap();
        }
        let mut summary = div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .line_height(px(18.))
            .when(compact, |d| d.w_full())
            .child(
                div()
                    .flex()
                    .when(!compact, |d| d.flex_col())
                    .when(compact, |d| d.items_center().justify_between())
                    .child(self.heading("CPU", "cpu", BLUE))
                    .when_some(load, |d, value| {
                        d.child(
                            caption(value, if compact { 23. } else { 34. }, TEXT)
                                .line_height(px(if compact { 30. } else { 48. }))
                                .font_weight(FontWeight::MEDIUM),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .when(!compact, |d| d.flex_col().gap(px(2.)))
                    .when(compact, |d| d.items_center().justify_between().gap(px(5.)))
                    .child(
                        caption(m.chip().to_owned(), 13., TEXT)
                            .when(!compact, |d| d.w(px(SIDEBAR)))
                            .min_w_0()
                            .truncate(),
                    )
                    .child(caption(cores, 12., SECONDARY).flex_none()),
            )
            .child(readout(Some(spoken)));
        if !report.core_load.iter().any(Option::is_some) {
            return summary.py(px(10.));
        }
        let mut ids = div().flex().flex_col().items_end().w(px(LEFT)).pr(px(8.));
        let mut values = div().flex().flex_col().items_end().w(px(RIGHT));
        let mut spoken = String::from("Core activity");
        let mut loads = Vec::new();
        for (i, current) in report.core_load.iter().enumerate() {
            let Some(percent) = current else { continue };
            let index = i + 1;
            ids = ids.child(
                caption(index.to_string(), 10.5, MUTED)
                    .h(px(row))
                    .line_height(px(row)),
            );
            values = values.child(
                caption(format!("{percent:.0}%"), 11., TEXT)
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
        if !compact {
            summary = summary.child(
                line()
                    .mt(px(12.))
                    .gap(px(3.))
                    .child(caption("0%", 10.5, MUTED).mr(px(2.)))
                    .children((0..=7).map(|i| {
                        div()
                            .size(px(9.))
                            .rounded(px(1.5))
                            .bg(heat(i as f32 * 100. / 7.))
                    }))
                    .child(caption("100%", 10.5, MUTED).ml(px(2.))),
            );
        }
        let height = row * loads.len() as f32;
        let start = timeline.samples.iter().take_while(|s| s.is_none()).count();
        let chart = timeline.plot("core-map", height, cx, move |bounds, step, window| {
            let gap = (step * 0.18).min(px(2.));
            let width = (step - gap).max(px(1.));
            for (i, series) in loads.iter().enumerate() {
                // A fine grid guides the eye across the unrecorded part of each row.
                for j in 0..start {
                    let x = bounds.left() + step * (j as f32 + 0.5);
                    let y = bounds.top() + px(row * (i as f32 + 0.5));
                    window.paint_quad(fill(
                        Bounds::new(point(x, y), size(px(1.), px(1.))),
                        rgb(0x383b42),
                    ));
                }
                for (j, load) in series.iter().enumerate().skip(start) {
                    let Some(load) = load else { continue };
                    let origin = point(
                        bounds.left() + step * j as f32 + gap * 0.5,
                        bounds.top() + px(row * i as f32 + 1.),
                    );
                    let cell = Bounds::new(origin, size(width, px(row - 2.)));
                    window.paint_quad(fill(cell, heat(*load)).corner_radii(px(1.5)));
                }
            }
        });
        track(
            compact,
            summary,
            line()
                .h(px(height))
                .child(readout(Some(spoken)))
                .child(ids)
                .child(chart.flex_1())
                .child(values),
        )
    }

    fn sensor_chart(
        &self,
        r: &Report,
        timeline: &Timeline,
        fans: bool,
        height: f32,
        compact: bool,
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
            let title = if r.machine.hardware.celsius.iter().any(|&c| c > 0.) {
                "Temperature"
            } else {
                "Thermal state"
            };
            (title, "thermometer", "°C", vec![Sensor::Cpu, Sensor::Gpu])
        };
        let mut legend = div()
            .flex()
            .when(compact, |d| d.flex_wrap().gap_x(px(18.)).gap_y(px(4.)))
            .when(!compact, |d| d.flex_col().gap(px(2.)));
        let mut spoken = name.to_string();
        let mut series = Vec::new();
        for sensor in sensors {
            let Some(value) = sensor.read(r) else {
                continue;
            };
            let (label, color) = sensor.legend();
            write!(spoken, ", {label} {value:.0} {unit}").unwrap();
            legend = legend.child(
                line()
                    .gap(px(5.))
                    .child(dot(color))
                    .child(caption(label, 12., SECONDARY))
                    .when(!compact, |d| d.child(div().flex_1()))
                    .child(
                        caption(format!("{value:.0}"), 15., TEXT).font_weight(FontWeight::MEDIUM),
                    )
                    .child(caption(unit, 12., SECONDARY)),
            );
            let values = timeline
                .samples
                .iter()
                .map(|sample| sensor.read(sample.as_ref()?))
                .collect::<Vec<_>>();
            series.push((color, values));
        }
        let mut heading = self.heading(name, symbol, SECONDARY);
        let mut states = Vec::new();
        if !fans && let Some(state) = r.machine.hardware.thermal() {
            heading =
                heading
                    .child(div().flex_1())
                    .child(caption(state, 11., thermal_color(state)));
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
        let summary = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .line_height(px(18.))
            .when(compact, |d| d.w_full())
            .child(heading)
            .when(!series.is_empty(), |d| d.child(legend));
        let height = if series.is_empty() { 16. } else { height };
        let selected = timeline.selected;
        let range = chart_range(&series, fans);
        let plot = timeline.plot(name, height, cx, move |bounds, step, window| {
            let strip = if series.is_empty() {
                bounds.size.height
            } else {
                px(3.)
            };
            for (i, state) in states.into_iter().enumerate() {
                if let Some(color) = state {
                    window.paint_quad(
                        fill(
                            Bounds::new(
                                point(bounds.left() + step * i as f32, bounds.bottom() - strip),
                                size((step - px(1.)).max(px(1.)), strip),
                            ),
                            Hsla::from(rgb(color)).opacity(0.65),
                        )
                        .corner_radii(px(1.)),
                    );
                }
            }
            if let Some(scale) = range {
                draw_traces(window, bounds, step, scale, series, selected);
            }
        });
        let graph = line().pl(px(LEFT)).child(plot.flex_1()).child(
            div()
                .flex()
                .flex_col()
                .w(px(RIGHT))
                .h(px(height))
                .items_end()
                .justify_between()
                .when_some(range, |d, (low, high)| {
                    let suffix = if fans { "" } else { "°" };
                    d.child(caption(format!("{high:.0}{suffix}"), 11., MUTED))
                        .child(caption(format!("{low:.0}{suffix}"), 11., MUTED))
                }),
        );
        Some(
            track(compact, summary, graph)
                .border_t_1()
                .border_color(rgb(0x292b30))
                .child(readout(Some(spoken))),
        )
    }

    fn details(&self, r: &Report, compact: bool) -> Div {
        let m = &r.machine;
        let h = &m.hardware;
        let mut gpu = Vec::new();
        if let Some(name) = h.gpu_name() {
            gpu.push((
                name,
                if h.gpu_cores > 0 {
                    format!("{} cores", h.gpu_cores)
                } else {
                    String::new()
                },
            ));
        } else if h.gpu_cores > 0 {
            gpu.push(("Cores", h.gpu_cores.to_string()));
        }
        if h.renderer >= 0 {
            gpu.push(("Renderer", format!("{}%", h.renderer)));
        }
        if h.tiler >= 0 {
            gpu.push(("Tiler", format!("{}%", h.tiler)));
        }
        if h.gpu_memory < u64::MAX {
            gpu.push((
                "Shared memory",
                format!("{:.2} GiB", h.gpu_memory as f64 / GIB),
            ));
        }
        let memory = vec![
            ("Total", format!("{:.0} GiB", m.ram as f64 / GIB)),
            ("Wired", format!("{:.2} GiB", h.wired as f64 / GIB)),
            (
                "Compressed",
                format!("{:.2} GiB", h.compressed as f64 / GIB),
            ),
        ];
        let mut battery = Vec::new();
        if let Some(source) = h.power() {
            battery.push(("Power", source.to_owned()));
        }
        if h.cycles >= 0 {
            battery.push(("Cycles", h.cycles.to_string()));
        }
        let mut info = div()
            .flex()
            .flex_none()
            .border_t_1()
            .border_color(rgb(BORDER))
            .when(compact, |d| d.flex_col())
            .when(!compact, |d| d.py(px(10.)));
        let mut first = true;
        for (title, symbol, color, reading, fields) in [
            (
                "GPU",
                Column::Gpu.symbol(),
                Column::Gpu.color(),
                r.system.gpu.map(|v| (format!("{v:.0}%"), v as f32 / 10.)),
                gpu,
            ),
            (
                "Memory",
                Column::Memory.symbol(),
                Column::Memory.color(),
                (m.ram > 0).then(|| {
                    (
                        format!("{:.2} GiB", r.system.memory as f64 / GIB),
                        10. * r.system.memory as f32 / m.ram as f32,
                    )
                }),
                memory,
            ),
            (
                "Battery",
                "bolt.fill",
                GREEN,
                (m.battery >= 0).then(|| (format!("{}%", m.battery), m.battery as f32 / 10.)),
                battery,
            ),
        ] {
            if fields.is_empty() && reading.is_none() {
                continue;
            }
            let mut spoken = title.to_string();
            let mut block = div()
                .flex()
                .flex_col()
                .gap(px(if compact { 4. } else { 2. }))
                .line_height(px(15.))
                .min_w_0()
                .when(!compact, |d| {
                    d.flex_1()
                        .when(!first, |d| d.ml(px(20.)).pl(px(20.)).border_l_1())
                })
                .when(compact, |d| d.py(px(11.)).when(!first, |d| d.border_t_1()))
                .border_color(rgb(BORDER))
                .child(
                    self.heading(title, symbol, color)
                        .line_height(px(22.))
                        .mb(px(4.))
                        .when_some(reading, |d, (value, level)| {
                            write!(spoken, ", {value}").unwrap();
                            d.child(div().flex_1())
                                .child(meter(level, color))
                                .child(caption(value, 16., TEXT).font_weight(FontWeight::MEDIUM))
                        }),
                );
            for (label, value) in fields {
                write!(spoken, ", {label} {value}").unwrap();
                block = block.child(
                    line()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            caption(label.to_owned(), 12., SECONDARY)
                                .min_w_0()
                                .truncate(),
                        )
                        .child(caption(value, 12., TEXT).flex_none()),
                );
            }
            info = info.child(block.child(readout(Some(spoken))));
            first = false;
        }
        info
    }

    pub(super) fn hardware(
        &self,
        r: &Report,
        compact: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let timeline = Timeline::new(&self.history);
        let height: f32 = window.viewport_size().height.into();
        let cores = r.core_load.len().max(1) as f32;
        let (row, chart_height) = if compact {
            (13., 70.)
        } else {
            // Allow for the title, footer, time axis, details and track spacing.
            let available = height - 274.;
            let row = (available * 0.56 / cores).clamp(13., 22.).floor();
            (row, ((available - row * cores) * 0.5).clamp(62., 180.))
        };
        let mut tracks = div()
            .id("hardware-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .px(px(if compact { 14. } else { 19. }))
            .child(self.core_map(r, &timeline, row, compact, cx));
        for fans in [false, true] {
            if let Some(chart) = self.sensor_chart(r, &timeline, fans, chart_height, compact, cx) {
                tracks = tracks.child(chart);
            }
        }
        tracks
            .child(timeline.axis(compact))
            .child(self.details(r, compact))
    }
}

fn draw_traces(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    step: Pixels,
    (low, high): (f32, f32),
    series: Vec<(u32, Vec<Option<f32>>)>,
    selected: Option<usize>,
) {
    let top = bounds.top() + px(7.);
    let h = bounds.size.height - px(16.);
    for j in 0..3 {
        let y = top + h * (j as f32 / 2.);
        window.paint_quad(fill(
            Bounds::new(point(bounds.left(), y), size(bounds.size.width, px(1.))),
            rgb(0x282a2e),
        ));
    }
    for (color, values) in series {
        let mut path = PathBuilder::stroke(px(1.75));
        let tint = Hsla::from(rgb(color)).opacity(0.31);
        let mut connected = false;
        for (i, value) in values.iter().enumerate() {
            let Some(value) = value else {
                connected = false;
                continue;
            };
            let x = bounds.left() + step * (i as f32 + 0.5);
            let y = top + h * ((high - value) / (high - low));
            let p = point(x, y);
            if connected {
                path.line_to(p);
            } else {
                path.move_to(p);
            }
            let mut dot_y = top + h - px(4.);
            while dot_y > y + px(2.) {
                window.paint_quad(fill(
                    Bounds::new(point(x - px(0.75), dot_y), size(px(1.5), px(1.5))),
                    tint,
                ));
                dot_y -= px(4.);
            }
            let last = values.get(i + 1).is_none_or(Option::is_none);
            if selected.unwrap_or(values.len() - 1) == i || (!connected && last) {
                window.paint_quad(
                    fill(
                        Bounds::new(point(x - px(3.), y - px(3.)), size(px(6.), px(6.))),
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
}

fn chart_range(series: &[(u32, Vec<Option<f32>>)], fans: bool) -> Option<(f32, f32)> {
    let mut readings = series.iter().flat_map(|(_, v)| v.iter().flatten().copied());
    let first = readings.next()?;
    let (low, high) = readings.fold((first, first), |(lo, hi), v| (lo.min(v), hi.max(v)));
    let step = if fans { 100. } else { 5. };
    let bottom = ((low / step).floor() * step).max(0.);
    let top = (high / step).ceil() * step;
    Some((bottom, top.max(bottom + 2. * step)))
}

#[cfg(test)]
mod tests {
    use super::{HISTORY, History, Sensor, Timeline, chart_range, sample_at};

    #[test]
    fn the_first_reading_only_occupies_the_last_column() {
        let mut history = History::default();
        history.record(crate::Sample::system(false).unwrap().report(None).into());
        let slots = history.hardware_slots();
        let timeline = Timeline::new(&history);
        assert_eq!(timeline.samples.len(), HISTORY);
        for (i, sample) in timeline.samples.iter().enumerate() {
            let hit = sample_at(&slots, (i as f32 + 0.5) / HISTORY as f32);
            assert_eq!(hit, (i == HISTORY - 1).then_some(0));
            assert_eq!(sample.is_some(), hit.is_some());
        }
    }

    #[test]
    fn axes_cover_both_traces_and_distinguish_stopped_fans_from_absent_ones() {
        assert_eq!(chart_range(&[(0, vec![None])], true), None);
        let (low, high) = chart_range(&[(0, vec![None, Some(0.)])], true).unwrap();
        assert!(low == 0. && high > low);
        let traces = [(0, vec![Some(41.3), None]), (1, vec![None, Some(76.1)])];
        let (low, high) = chart_range(&traces, false).unwrap();
        assert!(low <= 41.3 && high >= 76.1);
    }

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
