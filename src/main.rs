mod cli;
mod graphics;
mod hardware;
mod remote;
mod selection;
mod stats;
mod updates;

use gpui::{prelude::*, *};
use graphics::{Icons, ProcessAction, graph, meter, readout, shadow, tween};
use selection::{Row, Search, Selection, expanded};
use stats::{Pressure, Report, Sample, Usage};
use std::{
    cell::Cell,
    cmp::Ordering,
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

static SETTINGS_TX: OnceLock<smol::channel::Sender<()>> = OnceLock::new();

extern "C" fn settings_changed() {
    if let Some(tx) = SETTINGS_TX.get() {
        let _ = tx.try_send(());
    }
}

const BG: u32 = 0x131416;
const PANEL: u32 = 0x1e1f22;
const BORDER: u32 = 0x333438;
const TEXT: u32 = 0xf2f2f3;
const SECONDARY: u32 = 0xb0b1b8;
const MUTED: u32 = 0x8f919b;
const GREEN: u32 = 0x72dfb0;
const BLUE: u32 = 0x76aeff;
const GIB: f64 = 1_073_741_824.;
const HISTORY: usize = 60;

impl Pressure {
    fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Warning => "Warning",
            Self::Critical => "Critical",
            Self::Unknown => "—",
        }
    }
    fn color(self) -> u32 {
        match self {
            Self::Normal => GREEN,
            Self::Warning => 0xffb869,
            Self::Critical => 0xff837e,
            Self::Unknown => MUTED,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Column {
    Name,
    #[default]
    Cpu,
    Memory,
    Disk,
    Network,
    Gpu,
    Download,
    Upload,
}

const METRICS: [Column; 5] = [
    Column::Cpu,
    Column::Memory,
    Column::Disk,
    Column::Network,
    Column::Gpu,
];

const SPLIT_METRICS: [Column; 6] = [
    Column::Cpu,
    Column::Memory,
    Column::Disk,
    Column::Download,
    Column::Upload,
    Column::Gpu,
];

#[derive(Clone)]
struct ChartDrag {
    metric: Column,
    bounds: Rc<Cell<Bounds<Pixels>>>,
}

fn speed(n: u64) -> (String, &'static str) {
    let units = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 999.5 && i + 1 < units.len() {
        v /= 1000.;
        i += 1;
    }
    let precision = usize::from(v < 100. && i > 0);
    (format!("{v:.precision$}"), units[i])
}

fn speed_text(n: u64) -> String {
    let (mut text, unit) = speed(n);
    text.push(' ');
    text + unit
}

fn network_card_text(network: Option<[u64; 2]>) -> String {
    match network {
        Some([rx, tx]) => format!("↓ {}\n↑ {}", speed_text(rx), speed_text(tx)),
        None => "—".into(),
    }
}

fn network_summary(network: Option<[u64; 2]>, partial: bool) -> String {
    let prefix = if partial { "≈" } else { "" };
    match network {
        None => "—".into(),
        Some([0, 0]) => format!("{prefix}0 B/s"),
        Some([rx, 0]) => format!("{prefix}↓ {}", speed_text(rx)),
        Some([0, tx]) => format!("{prefix}↑ {}", speed_text(tx)),
        Some([rx, tx]) => format!("{prefix}↓ {}  ↑ {}", speed_text(rx), speed_text(tx)),
    }
}

fn network_spoken(network: Option<[u64; 2]>, partial: bool) -> String {
    let prefix = if partial { "about " } else { "" };
    match network {
        None => "unavailable".into(),
        Some([0, 0]) => format!("{prefix}0 B/s"),
        Some([rx, 0]) => format!("Download {prefix}{}", speed_text(rx)),
        Some([0, tx]) => format!("Upload {prefix}{}", speed_text(tx)),
        Some([rx, tx]) => format!(
            "Download {prefix}{}, Upload {prefix}{}",
            speed_text(rx),
            speed_text(tx)
        ),
    }
}

fn normalize_series(values: &mut [f32], max: f32) {
    for sample in values {
        if *sample >= 0. {
            *sample = (*sample / max).min(1.);
        }
    }
}

fn scale_network_series(down: &mut [f32], up: &mut [f32], relative: bool) {
    let peak = |values: &[f32]| values.iter().copied().fold(0f32, f32::max);
    let peak_down = peak(down);
    let peak_up = peak(up);
    if relative {
        let max = (peak_down.max(peak_up) * 1.1).max(1.);
        normalize_series(down, max);
        normalize_series(up, max);
    } else {
        normalize_series(down, (peak_down * 1.1).max(1.));
        normalize_series(up, (peak_up * 1.1).max(1.));
    }
}

fn network_cell(usage: Usage, partial: bool, color: u32, compact: bool) -> Div {
    let prefix = || {
        div()
            .flex_none()
            .text_size(px(10.5))
            .text_color(rgb(MUTED))
            .child("≈")
    };
    let part = |arrow: &'static str, tint: u32, value: u64, approx: bool, stacked: bool| {
        line()
            .justify_end()
            .gap(px(1.5))
            .when(approx && !stacked, |d| d.text_size(px(11.)))
            .when(approx, |d| d.child(prefix()))
            .child(
                div()
                    .flex_none()
                    .when(!stacked, |d| d.text_size(px(11.)))
                    .text_color(rgb(tint))
                    .child(arrow),
            )
            .child(div().text_color(rgb(color)).child(speed_text(value)))
    };
    match usage.network {
        None => div().text_right().child("—"),
        Some([0, 0]) => div()
            .text_right()
            .child(if partial { "≈0 B/s" } else { "0 B/s" }),
        Some([rx, 0]) => part("↓", GREEN, rx, partial, false),
        Some([0, tx]) => part("↑", BLUE, tx, partial, false),
        Some([rx, tx]) => div()
            .flex()
            .flex_col()
            .items_end()
            .justify_center()
            .text_size(px(if compact { 10. } else { 10.5 }))
            .line_height(px(if compact { 12. } else { 13. }))
            .child(part("↓", GREEN, rx, partial, true))
            .child(part("↑", BLUE, tx, false, true)),
    }
}

fn inspect_sort(
    original: Column,
    metric: Column,
    current_sort: Column,
    split_local: bool,
) -> Column {
    if metric == Column::Network && split_local {
        if original == Column::Upload || current_sort == Column::Upload {
            Column::Upload
        } else {
            Column::Download
        }
    } else {
        metric
    }
}

impl Column {
    fn sortable(self, device: Option<&remote::Device>) -> bool {
        device.is_none_or(|d| {
            !matches!(
                self,
                Self::Network | Self::Download | Self::Upload | Self::Gpu
            ) && !(d.windows && self == Self::Disk)
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Cpu => "CPU",
            Self::Memory => "Memory",
            Self::Disk => "Disk",
            Self::Network => "Network",
            Self::Download => "Download",
            Self::Upload => "Upload",
            Self::Gpu => "GPU",
        }
    }
    fn color(self) -> u32 {
        match self {
            Self::Name => TEXT,
            Self::Cpu => BLUE,
            Self::Memory => 0xbda2ff,
            Self::Disk => 0xffac6d,
            Self::Network | Self::Download => GREEN,
            Self::Upload => BLUE,
            Self::Gpu => 0xff8eac,
        }
    }
    fn symbol(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memorychip",
            Self::Disk => "internaldrive",
            Self::Network => "arrow.up.arrow.down",
            Self::Download => "arrow.down",
            Self::Upload => "arrow.up",
            Self::Gpu => "cube",
            Self::Name => "square.grid.2x2",
        }
    }
    fn value(self, u: Usage) -> Option<f64> {
        match self {
            Self::Name => None,
            Self::Cpu => u.cpu,
            Self::Gpu => u.gpu,
            Self::Memory => Some(u.memory as f64),
            Self::Disk => u.disk.map(|[a, b]| a as f64 + b as f64),
            Self::Network => u.network.map(|[a, b]| a as f64 + b as f64),
            Self::Download => u.network.map(|[rx, _]| rx as f64),
            Self::Upload => u.network.map(|[_, tx]| tx as f64),
        }
    }

    fn display(self, u: Usage, card: bool) -> (String, &'static str) {
        let Some(v) = self.value(u) else {
            return ("—".into(), "");
        };
        self.format_value(v, card)
    }

    fn format_value(self, v: f64, card: bool) -> (String, &'static str) {
        match self {
            Self::Gpu if card => (format!("{v:.0}"), "%"),
            Self::Cpu | Self::Gpu if !card && v > 0.0 && v < 0.05 => ("<0.1".into(), "%"),
            Self::Cpu | Self::Gpu => (format!("{v:.1}"), "%"),
            Self::Memory if card => (format!("{:.1}", v / GIB), "GB"),
            Self::Memory if v >= GIB => (format!("{:.2}", v / GIB), "GB"),
            Self::Memory if v >= 1_048_576. => (format!("{:.0}", v / 1_048_576.), "MB"),
            Self::Memory => (format!("{:.0}", v / 1024.), "KB"),
            _ => speed(v as u64),
        }
    }

    fn cell_text(self, usage: Usage, partial: bool) -> String {
        if self == Self::Network {
            return network_summary(usage.network, partial);
        }
        let (mut text, unit) = self.display(usage, false);
        if !matches!(unit, "" | "%") {
            text.push(' ');
        }
        text.push_str(unit);
        if partial || (self == Self::Memory && usage.resident_only) {
            text.insert(0, '≈');
        }
        text
    }

    fn detail(self, u: Usage) -> String {
        match self {
            Self::Name => "Expand an app to see its processes".into(),
            Self::Cpu => "Share of total CPU capacity across all cores".into(),
            Self::Gpu if u.gpu.is_none() => "GPU time unavailable".into(),
            Self::Gpu => {
                "GPU time as a percentage of elapsed time\nOverlapping work can exceed 100%".into()
            }
            Self::Memory if u.resident_only => {
                "Includes resident memory for protected processes".into()
            }
            Self::Memory => "Memory footprint, including compressed pages".into(),
            Self::Disk => u
                .disk
                .map(|[a, b]| format!("Read {}    Write {}", speed_text(a), speed_text(b)))
                .unwrap_or_else(|| "Disk counters unavailable".into()),
            Self::Network | Self::Download | Self::Upload => u
                .network
                .map(|[a, b]| format!("Download {}    Upload {}", speed_text(a), speed_text(b)))
                .unwrap_or_else(|| "Network counters unavailable".into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Apps,
    Background,
}

impl Filter {
    fn cycle(self, reverse: bool) -> Self {
        match (self, reverse) {
            (Self::All, false) | (Self::Background, true) => Self::Apps,
            (Self::Apps, false) | (Self::All, true) => Self::Background,
            (Self::Background, false) | (Self::Apps, true) => Self::All,
        }
    }
}

impl stats::Group {
    fn partial(&self, metric: Column) -> bool {
        metric != Column::Memory
            && metric.value(self.usage).is_some()
            && self.members.iter().any(|p| metric.value(p.usage).is_none())
    }

    fn increase(&self, old: Option<&Self>, metric: Column) -> Option<f64> {
        let measured = |g: &Self| metric.value(g.usage).filter(|_| !g.partial(metric));
        // New groups started at zero. Existing groups with missing counters did not.
        let change = measured(self)? - old.map_or(Some(0.), measured)?;
        (change > 0.).then_some(change)
    }
}

#[derive(Clone, Copy)]
enum Detail {
    Pause,
    Terminal,
    Chart(Column),
    Cell(usize, Column),
}

struct Tip(Entity<Raster>, Detail);

impl Render for Tip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let raster = self.0.read(cx);
        let text = raster.detail(self.1);
        // The native chart layers sit above GPUI. Keep their help below the plots.
        let clearance = if matches!(self.1, Detail::Chart(_)) {
            let bottom = raster.plots().last().unwrap().bounds.get().bottom();
            (bottom + px(5.) - window.mouse_position().y).max(px(0.))
        } else {
            px(0.)
        };
        div().pt(clearance).child(
            div()
                .text_size(px(12.))
                .text_color(rgb(TEXT))
                .px(px(9.))
                .py(px(6.))
                .bg(rgb(0x2b2c30))
                .border_1()
                .border_color(rgb(0x44454a))
                .max_w(px(352.))
                .rounded(px(5.))
                .shadow(shadow())
                .child(text),
        )
    }
}

fn tip(cx: &Context<Raster>, detail: Detail) -> impl Fn(&mut Window, &mut App) -> AnyView + use<> {
    let raster = cx.entity();
    move |_, cx| {
        cx.new(|cx| {
            cx.observe(&raster, |_, _, cx| cx.notify()).detach();
            Tip(raster.clone(), detail)
        })
        .into()
    }
}

fn line() -> Div {
    div().flex().items_center()
}

fn caption(text: impl IntoElement, size: f32, color: u32) -> Div {
    div().text_size(px(size)).text_color(rgb(color)).child(text)
}

fn dot(color: u32) -> Div {
    div().size(px(6.)).rounded_full().bg(rgb(color))
}

struct Inspection {
    index: usize,
    metric: Column,
    increases: Result<Increases, &'static str>,
}

struct Increases {
    seconds: u64,
    groups: Vec<(String, f64)>,
}

#[derive(Default)]
struct History {
    frames: VecDeque<Arc<Report>>,
    incoming: VecDeque<Arc<Report>>,
    selected: Option<Inspection>,
    parked: HashMap<cli::history::Host, VecDeque<Arc<Report>>>,
}

impl History {
    fn peak(&self, metric: Column) -> Option<usize> {
        // On a plateau, inspect the first reading so the rise is still in the comparison.
        self.frames
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(i, r)| Some((i, metric.value(r.system)?)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    fn increases(&self, index: usize, metric: Column) -> Result<Increases, &'static str> {
        let current = &self.frames[index];
        let mut start = index;
        while start > 0
            && self.frames[start].follows(&self.frames[start - 1])
            && current.machine.uptime() - self.frames[start - 1].machine.uptime() <= 10.5
        {
            start -= 1;
        }
        let before = &self.frames[start];
        if start == index || metric.value(before.system).is_none() {
            return Err("Select a later point to compare");
        }
        if metric.value(current.system).is_none()
            || (matches!(metric, Column::Network | Column::Download | Column::Upload)
                && !(current.network_ok && before.network_ok))
            || (metric == Column::Gpu && !(current.gpu_ok && before.gpu_ok))
        {
            return Err("App readings unavailable");
        }
        let mut changes: Vec<_> = current
            .increases(before, metric)
            .map(|(g, change)| (g.name(), change))
            .collect();
        changes.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        let seconds = (current.machine.uptime() - before.machine.uptime()).round() as u64;
        Ok(Increases {
            seconds: seconds.max(1),
            groups: changes
                .into_iter()
                .take(3)
                .map(|(name, change)| (name.to_owned(), change))
                .collect(),
        })
    }

    fn switch(&mut self, from: Option<&remote::Device>, to: Option<&remote::Device>, forget: bool) {
        use cli::history::host;
        self.resume();
        let next = self.parked.remove(&host(to)).unwrap_or_default();
        let previous = std::mem::replace(&mut self.frames, next);
        if !forget && !previous.is_empty() {
            self.parked.insert(host(from), previous);
        }
    }

    fn current(&self) -> Option<&Report> {
        self.frames.get(self.index()).map(Arc::as_ref)
    }

    fn index(&self) -> usize {
        self.selected
            .as_ref()
            .map(|point| point.index)
            .unwrap_or_else(|| self.frames.len().saturating_sub(1))
    }

    // A gap occupies one blank slot. Drawing and hit testing use the same positions.
    fn slots(&self) -> Vec<Option<usize>> {
        let mut slots = Vec::with_capacity(self.frames.len());
        for (i, report) in self.frames.iter().enumerate() {
            if i > 0 && !report.follows(&self.frames[i - 1]) {
                slots.push(None);
            }
            slots.push(Some(i));
        }
        slots
    }

    fn trim(frames: &mut VecDeque<Arc<Report>>) {
        frames.drain(..frames.len().saturating_sub(HISTORY));
    }

    fn record(&mut self, report: Arc<Report>) {
        // Don't move the graph under the pointer. Keep recording a fresh minute behind it.
        let frames = if self.selected.is_some() {
            &mut self.incoming
        } else {
            &mut self.frames
        };
        if frames.back().is_some_and(|r| r.system.cpu.is_none()) {
            frames.pop_back();
        }
        // Discard stale readings after system sleep, but keep deliberately parked history.
        if frames.back().is_some_and(|last| {
            report.timestamp - last.timestamp > HISTORY as i64
                && report.previous_tick == Some(last.machine.uptime())
        }) {
            frames.clear();
        }
        frames.push_back(report);
        Self::trim(frames);
    }

    fn resume(&mut self) {
        self.selected = None;
        self.frames.append(&mut self.incoming);
        Self::trim(&mut self.frames);
    }

    fn time(&self) -> Option<String> {
        local_time(self.frames.get(self.selected.as_ref()?.index)?.timestamp)
    }
}

fn local_time(timestamp: libc::time_t) -> Option<String> {
    let mut time = std::mem::MaybeUninit::uninit();
    let local = unsafe { libc::localtime_r(&timestamp, time.as_mut_ptr()).as_ref()? };
    Some(format!(
        "{:02}:{:02}:{:02}",
        local.tm_hour, local.tm_min, local.tm_sec
    ))
}

impl Report {
    fn increases<'a>(
        &'a self,
        before: &Report,
        metric: Column,
    ) -> impl Iterator<Item = (&'a stats::Group, f64)> {
        let old: HashMap<_, _> = before.groups.iter().map(|g| (&g.key, g)).collect();
        self.groups.iter().filter_map(move |g| {
            let change = g.increase(old.get(&g.key).copied(), metric)?;
            Some((g, change))
        })
    }

    fn follows(&self, earlier: &Report) -> bool {
        self.previous_tick == Some(earlier.machine.uptime())
            && (0..=2).contains(&(self.timestamp - earlier.timestamp))
    }
}

struct Raster {
    terminal: bool,
    show_hardware: bool,
    split_network: bool,
    relative_network_graph: bool,
    device: Option<remote::Device>,
    focus: FocusHandle,
    font: Font,
    icons: Icons,
    plots: [ChartDrag; METRICS.len()],
    motion: bool,
    error: Option<&'static str>,
    history: History,
    archive: Option<cli::history::Archive>,
    sampling: Option<Task<()>>,
    _settings_watch: Task<()>,
    refreshing: bool,
    filter: Filter,
    query: String,
    searching: bool,
    select_all: bool,
    sort: Column,
    descending: bool,
    expanded: HashMap<Arc<str>, bool>,
    rows: Vec<Row>,
    search: Search,
    selection: Selection,
    scroll: UniformListScrollHandle,
    peak: f64,
}

impl Raster {
    fn sortable(&self, column: Column) -> bool {
        column.sortable(self.device.as_ref())
    }

    fn plots(&self) -> &[ChartDrag] {
        &self.plots[..METRICS.len() - usize::from(self.device.is_some())]
    }

    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut font = font(".SystemUIFont");
        font.features = FontFeatures(Arc::new(vec![("tnum".into(), 1)]));
        let focus = cx.focus_handle();
        focus.focus(window);
        window.on_window_should_close(cx, |_, cx| {
            cx.hide();
            false
        });
        cx.observe_window_activation(window, |_, w, cx| {
            if w.is_window_active() {
                cx.notify();
            }
        })
        .detach();
        let (tx, rx) = smol::channel::unbounded();
        let _ = SETTINGS_TX.set(tx);
        unsafe { graphics::raster_on_settings_change(settings_changed) };
        let settings_watch = cx.spawn(async move |view, cx| {
            while rx.recv().await.is_ok() {
                let _ = view.update(cx, |v, cx| v.sync_settings(cx));
            }
        });
        Self {
            device: None,
            terminal: false,
            show_hardware: false,
            split_network: unsafe { graphics::raster_split_network_columns() },
            relative_network_graph: unsafe { graphics::raster_relative_network_graph() },
            focus,
            font,
            icons: Icons::default(),
            plots: METRICS.map(|metric| ChartDrag {
                metric,
                bounds: Rc::default(),
            }),
            motion: true,
            error: None,
            history: History::default(),
            archive: cli::history::Archive::start()
                .map_err(|error| eprintln!("Raster history: {error}"))
                .ok(),
            sampling: Some(Self::sample(None, cx)),
            _settings_watch: settings_watch,
            refreshing: false,
            filter: Filter::All,
            query: String::new(),
            searching: false,
            select_all: false,
            sort: Column::Memory,
            descending: true,
            expanded: HashMap::new(),
            rows: Vec::new(),
            search: Search::new(""),
            selection: Selection::default(),
            scroll: UniformListScrollHandle::default(),
            peak: 0.,
        }
    }

    fn devices(&self, add: bool, cx: &mut Context<Self>) {
        let current = self.device.clone();
        // Let AppKit run the menu outside GPUI's input dispatch.
        cx.spawn(async move |view, cx| {
            let Some((device, forget)) = remote::choose(current.as_ref(), add) else {
                return;
            };
            let _ = view.update(cx, |v, cx| {
                if device != v.device {
                    let same_host = matches!((&v.device, &device), (Some(a), Some(b))
                        if a.target == b.target && a.windows == b.windows);
                    remote::hide_terminal(true);
                    v.terminal = device.as_ref().is_some_and(|d| {
                        d.on_switch != remote::OnSwitch::Monitor && d.open_terminal()
                    });
                    v.show_hardware = false;
                    v.device = device;
                    if v.device.is_some() && current.is_none() {
                        // The native layers outlive their GPUI card.
                        unsafe { graphics::raster_clear_plot(Column::Gpu as u32 - 1) };
                    }
                    if same_host {
                        v.searching = false;
                        v.rebuild(false);
                        cx.notify();
                        return;
                    }
                    if let Some(archive) = &v.archive {
                        archive.clear(current.as_ref().filter(|_| forget));
                    }
                    v.history
                        .switch(current.as_ref(), v.device.as_ref(), forget);
                    v.rows.clear();
                    v.expanded.clear();
                    v.selection = Selection::default();
                    v.scroll = UniformListScrollHandle::default();
                    v.query.clear();
                    v.filter = Filter::All;
                    if !v.sortable(v.sort) {
                        v.sort = Column::Memory;
                    }
                    v.rebuild(false);
                } else if v.error.is_none() && v.sampling.is_some() {
                    return;
                }
                v.searching = false;
                v.start_sampling(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(device) = &self.device else { return };
        if self.terminal {
            remote::hide_terminal(false);
            self.terminal = false;
            self.rebuild(false);
        } else {
            self.searching = false;
            self.terminal = device.open_terminal();
        }
        cx.notify();
    }

    fn start_sampling(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.refreshing = self.history.current().is_some();
        self.sampling = Some(Self::sample(self.device.clone(), cx));
        self.menu_status();
    }

    fn sample(device: Option<remote::Device>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |view, cx| {
            let mut previous = None;
            let mut session = None;
            let mut deadline = Instant::now();
            let mut retry = 2;
            loop {
                // Anchor readings to the same second grid even when macOS coalesces timers.
                let now = Instant::now();
                deadline = if previous.is_none() {
                    now + Duration::from_millis(400)
                } else if now.saturating_duration_since(deadline) >= Duration::from_secs(1) {
                    now + Duration::from_secs(1)
                } else {
                    deadline + Duration::from_secs(1)
                };
                let next = device
                    .is_none()
                    .then(|| cx.background_executor().timer(deadline - now));
                let host = device.clone();
                let connection = session.take();
                let baseline = previous.take();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let (connection, current) = match host {
                            Some(host) => {
                                host.sample(connection, remote::Sampling::DASHBOARD).await?
                            }
                            None => (
                                None,
                                Sample::collect(baseline.as_ref())
                                    .map_err(remote::Failure::Retry)?,
                            ),
                        };
                        let report = current.report(baseline.as_ref());
                        Ok((connection, current, Arc::new(report)))
                    })
                    .await;
                let stopped = matches!(result, Err(remote::Failure::Stop(_)));
                if view
                    .update(cx, |v, cx| {
                        match result {
                            Ok((connection, sample, report)) => {
                                session = connection;
                                retry = 2;
                                if report.system.cpu.is_some()
                                    && let Some(archive) = &v.archive
                                {
                                    archive.record(v.device.as_ref(), report.clone());
                                }
                                previous = Some(sample);
                                if report.system.cpu.is_none() && v.history.current().is_some() {
                                    return;
                                }
                                v.refreshing = false;
                                v.history.record(report);
                                let recovered = v.error.take().is_some();
                                v.menu_status();
                                if v.history.selected.is_none() {
                                    v.rebuild(false);
                                } else if !recovered {
                                    return;
                                }
                            }
                            Err(remote::Failure::Stop(reason) | remote::Failure::Retry(reason)) => {
                                if stopped {
                                    v.sampling = None;
                                }
                                if let Some(archive) = &v.archive {
                                    archive.clear(None);
                                }
                                v.error = Some(reason);
                                v.menu_status();
                            }
                        }
                        // Keep row indices and selections in sync, but don't paint a hidden window.
                        if !unsafe { graphics::raster_dashboard_hidden() } {
                            cx.notify();
                        }
                    })
                    .is_err()
                    || stopped
                {
                    break;
                }
                if previous.is_none() {
                    cx.background_executor()
                        .timer(Duration::from_secs(retry))
                        .await;
                    if device.is_some() {
                        retry = (retry * 2).min(30);
                    }
                } else if let Some(next) = next {
                    next.await;
                }
            }
        })
    }

    fn status(&self) -> (&'static str, u32) {
        if self.error.is_some() {
            (
                if self.sampling.is_some() {
                    "Retrying"
                } else {
                    "Offline"
                },
                0xff8d89,
            )
        } else if self.sampling.is_none() {
            ("Paused", 0xffb869)
        } else if self.history.current().is_none() || self.refreshing {
            (
                if self.device.is_some() {
                    "Connecting"
                } else {
                    "Starting"
                },
                MUTED,
            )
        } else {
            ("Live", GREEN)
        }
    }

    fn menu_status(&self) {
        let name = self.device.as_ref().map_or("Mac", |d| d.target.as_str());
        let latest = self
            .history
            .incoming
            .back()
            .or_else(|| self.history.frames.back());
        if self.sampling.is_some()
            && self.error.is_none()
            && !self.refreshing
            && let Some(r) = latest
            && let Some(cpu) = r.system.cpu
        {
            let ram = 100. * r.system.memory as f64 / r.machine.ram as f64;
            graphics::menu_status(name, &format!("CPU {cpu:.0}%  RAM {ram:.0}%"));
        } else {
            graphics::menu_status(name, self.status().0);
        }
    }

    fn detail(&self, detail: Detail) -> String {
        match (detail, self.history.current()) {
            (Detail::Terminal, _) => {
                let action = if self.terminal {
                    "Show processes"
                } else if self.device.as_ref().is_some_and(remote::Device::tmux) {
                    "Open tmux session"
                } else {
                    "Open SSH shell"
                };
                format!("{action}  ·  ⌘J")
            }
            (Detail::Pause, _) => {
                let action = if self.history.selected.is_some() {
                    "Return to live"
                } else if self.sampling.is_some() {
                    "Pause"
                } else if self.error.is_some() {
                    "Reconnect"
                } else {
                    "Resume"
                };
                format!(
                    "{action}  ·  {}",
                    if self.terminal { "⌘P" } else { "Space" }
                )
            }
            (_, None) if self.device.is_some() => "Connecting over SSH…".into(),
            (_, None) => "Reading system usage…".into(),
            (Detail::Chart(m), Some(r)) => {
                let meaning = if m == Column::Gpu {
                    match (r.system.gpu, r.gpu_ok) {
                        (None, _) => "GPU utilization unavailable",
                        (_, false) => "GPU utilization · App GPU time unavailable",
                        _ => "Device utilization · Rows show GPU time",
                    }
                    .into()
                } else if m == Column::Memory && self.device.is_some() {
                    "Physical memory in use".into()
                } else if m == Column::Memory {
                    match r.machine.pressure() {
                        Pressure::Normal => "Normal pressure · macOS is managing RAM efficiently",
                        Pressure::Warning => "Memory pressure is rising",
                        Pressure::Critical => "Critical memory pressure · close idle apps",
                        Pressure::Unknown => "Memory pressure is unavailable",
                    }
                    .to_owned()
                } else {
                    m.detail(r.system)
                };
                let hint = if self.sortable(m) && (m != Column::Gpu || r.gpu_ok) {
                    "Click to compare apps · Drag to rewind"
                } else {
                    "Device total only · Drag to rewind"
                };
                let mut tip = format!("{meaning}\n{hint}");
                if let Some(i) = self.history.peak(m) {
                    let peak = &self.history.frames[i];
                    let value = m.cell_text(peak.system, false);
                    if let Some(time) = local_time(peak.timestamp) {
                        write!(tip, "\n⌥-click for peak · {value} at {time}").unwrap();
                    }
                }
                tip
            }
            (Detail::Cell(index, m), Some(r)) => {
                let Some(&(i, j)) = self.rows.get(index) else {
                    return String::new();
                };
                let g = &r.groups[i];
                let p = j.map(|n| &g.members[n]);
                if m == Column::Name {
                    if p.is_none() && g.members.len() > 1 {
                        let mut label = format!("{}  ·  {} processes", g.name(), g.members.len());
                        let stopped = g.members.iter().filter(|p| p.stopped).count();
                        if stopped > 0 {
                            write!(label, "  ·  {stopped} suspended").unwrap();
                        }
                        return label;
                    }
                    let p = p.unwrap_or(&g.members[0]);
                    let state = if p.stopped { "  ·  Suspended" } else { "" };
                    return format!("{}  ·  PID {}{state}", p.name(), p.pid);
                }
                if self.device.is_some() && m == Column::Memory {
                    return "Resident memory · shared pages may count in multiple processes".into();
                }
                let mut value = m.detail(p.map_or(g.usage, |p| p.usage));
                if p.is_none() && g.partial(m) {
                    value.push_str("  ·  Partial reading");
                }
                value
            }
        }
    }

    fn rebuild(&mut self, reset_scroll: bool) {
        if self.terminal || self.show_hardware {
            self.rows.clear();
            return;
        }
        let Some(report) = self.history.current() else {
            return;
        };
        let (metric, desc) = (self.sort, self.descending);
        let direction = |order: Ordering| if desc { order.reverse() } else { order };
        let compare = |a, b| match (metric.value(a), metric.value(b)) {
            (Some(x), Some(y)) => direction(x.total_cmp(&y)),
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Equal,
        };
        let names = |left: &str, right: &str| {
            if metric == Column::Name {
                direction(left.to_lowercase().cmp(&right.to_lowercase()))
                    .then_with(|| left.cmp(right))
            } else {
                left.cmp(right)
            }
        };
        self.search = Search::new(&self.query);
        self.rows.clear();
        self.peak = 0.;
        for (i, g) in report.groups.iter().enumerate() {
            if (self.filter == Filter::Apps && !g.app)
                || (self.filter == Filter::Background && g.app)
            {
                continue;
            }
            let direct = self.search.group(g);
            if !direct && !g.members.iter().any(|p| self.search.matches(p)) {
                continue;
            }
            self.peak = self.peak.max(metric.value(g.usage).unwrap_or_default());
            self.rows.push((i, None));
            if g.members.len() > 1 && self.expanded.get(&g.key).copied().unwrap_or(!direct) {
                for (j, p) in g.members.iter().enumerate() {
                    if direct || self.search.matches(p) {
                        self.rows.push((i, Some(j)));
                    }
                }
            }
        }
        // Sort only visible indices. The CLI shares this immutable report.
        self.rows.sort_unstable_by(|&(i, child), &(j, other)| {
            let (a, b) = (&report.groups[i], &report.groups[j]);
            if i != j {
                return compare(a.usage, b.usage)
                    .then_with(|| names(a.name(), b.name()))
                    .then_with(|| a.key.cmp(&b.key));
            }
            let (Some(x), Some(y)) = (child, other) else {
                return child.cmp(&other);
            };
            let (a, b) = (&a.members[x], &b.members[y]);
            compare(a.usage, b.usage)
                .then_with(|| names(a.name(), b.name()))
                .then_with(|| a.pid.cmp(&b.pid))
        });
        if reset_scroll {
            self.selection = Selection::default();
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        } else {
            self.selection.refresh(report, &self.rows, &self.search);
        }
    }

    fn select_row(&mut self, index: usize, modifiers: Modifiers, cx: &mut Context<Self>) {
        let Some(report) = self.history.current() else {
            return;
        };
        self.searching = false;
        self.selection
            .select(report, &self.rows, &self.search, index, modifiers);
        cx.notify();
    }

    fn toggle_group(&mut self, key: Arc<str>, expanded: bool, cx: &mut Context<Self>) {
        self.searching = false;
        self.expanded.insert(key, !expanded);
        self.rebuild(false);
        cx.notify();
    }

    fn select_all_rows(&mut self, cx: &mut Context<Self>) {
        if let Some(report) = self.history.current() {
            self.selection.all(report, &self.rows, &self.search);
            self.searching = false;
            cx.notify();
        }
    }

    fn selected_index(&self) -> Option<usize> {
        self.selection.index(self.history.current()?, &self.rows)
    }

    fn selection_action(&mut self, action: ProcessAction, cx: &mut Context<Self>) {
        if let Some(report) = self.history.frames.get(self.history.index())
            && let Some(index) = self.selected_index()
        {
            self.row_action(report.clone(), index, action, cx);
        }
    }

    fn row_action(
        &mut self,
        report: Arc<Report>,
        index: usize,
        action: ProcessAction,
        cx: &mut Context<Self>,
    ) {
        if !self
            .history
            .frames
            .get(self.history.index())
            .is_some_and(|frame| Arc::ptr_eq(frame, &report))
        {
            return;
        }
        let Some(&row) = self.rows.get(index) else {
            return;
        };
        if matches!(action, ProcessAction::Menu(_))
            && (!self.selection.includes(&report, row, &self.search)
                || (expanded(&self.rows, index)
                    && !self.selection.contains(&report, row, &self.search)))
        {
            self.select_row(index, Modifiers::default(), cx);
        }
        self.searching = false;
        let selection = self.selection.clone();
        let expanded = expanded(&self.rows, index);
        let (i, j) = row;
        let local = self.device.is_none();
        let live = self.history.selected.is_none()
            && self.sampling.is_some()
            && !self.refreshing
            && self.error.is_none();
        // Keep the painted row while the live list resorts underneath AppKit's menu.
        cx.spawn(async move |view, cx| {
            let group = &report.groups[i];
            if graphics::process_action(
                group,
                j,
                expanded,
                selection.targets(&report),
                local,
                live,
                action,
            ) {
                let _ = view.update(cx, |v, cx| v.toggle_group(group.key.clone(), expanded, cx));
            }
        })
        .detach();
    }

    fn navigate(&mut self, key: &str, shift: bool, cx: &mut Context<Self>) {
        let Some(r) = self.history.current() else {
            return;
        };
        if self.rows.is_empty() {
            return;
        }
        let current = self.selection.index(r, &self.rows);
        let index = match (key, current) {
            ("end", _) => self.rows.len() - 1,
            ("home", _) => 0,
            ("down", Some(i)) => (i + 1).min(self.rows.len() - 1),
            ("up", Some(i)) => i.saturating_sub(1),
            ("left" | "right", Some(i)) => {
                let (group, child) = self.rows[i];
                let g = &r.groups[group];
                let open = child.is_some() || expanded(&self.rows, i);
                // Opening a disclosure never adds siblings or drops other selected rows.
                if g.members.len() > 1 && open == (key == "left") {
                    self.toggle_group(g.key.clone(), open, cx);
                    if let Some(index) = self.selected_index() {
                        self.scroll.scroll_to_item(index, ScrollStrategy::Top);
                    }
                }
                return;
            }
            _ => current.unwrap_or(0),
        };
        self.select_row(
            index,
            Modifiers {
                shift,
                ..Modifiers::default()
            },
            cx,
        );
        self.scroll.scroll_to_item(
            index,
            if matches!(key, "down" | "end") {
                ScrollStrategy::Bottom
            } else {
                ScrollStrategy::Top
            },
        );
    }

    fn sync_settings(&mut self, cx: &mut Context<Self>) {
        let split = unsafe { graphics::raster_split_network_columns() };
        let relative = unsafe { graphics::raster_relative_network_graph() };
        if self.split_network == split && self.relative_network_graph == relative {
            return;
        }
        self.split_network = split;
        self.relative_network_graph = relative;
        if self.device.is_none() {
            if self.split_network && self.sort == Column::Network {
                self.sort = Column::Download;
            } else if !self.split_network && matches!(self.sort, Column::Download | Column::Upload)
            {
                self.sort = Column::Network;
            }
        }
        self.rebuild(false);
        cx.notify();
    }

    fn order(&mut self, column: Column, cx: &mut Context<Self>) {
        let column = if column == Column::Network && self.device.is_none() && self.split_network {
            Column::Download
        } else {
            column
        };
        if !self.sortable(column) {
            return;
        }
        self.descending = if self.sort == column {
            !self.descending
        } else {
            column != Column::Name
        };
        self.sort = column;
        self.searching = false;
        self.rebuild(false);
        if let Some(index) = self.selected_index() {
            self.scroll.scroll_to_item(index, ScrollStrategy::Center);
        } else {
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        }
        cx.notify();
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        let inspecting = self.history.selected.is_some();
        if inspecting {
            self.history.resume();
            self.rebuild(true);
        }
        if self.sampling.is_none() {
            self.start_sampling(cx);
        } else if !inspecting {
            self.sampling = None;
            if let Some(archive) = &self.archive {
                archive.clear(None);
            }
            self.error = None;
            self.menu_status();
        }
        self.searching = false;
        cx.notify();
    }

    fn inspect_peak(&mut self, metric: Column, cx: &mut Context<Self>) {
        if let Some(index) = self.history.peak(metric) {
            self.inspect(metric, index, cx);
        }
    }

    fn inspect(&mut self, metric: Column, index: usize, cx: &mut Context<Self>) {
        let original = metric;
        let metric = match metric {
            Column::Name => Column::Cpu,
            Column::Download | Column::Upload => Column::Network,
            other => other,
        };
        let selected = &self.history.selected;
        if index >= self.history.frames.len()
            || selected
                .as_ref()
                .is_some_and(|p| (p.index, p.metric) == (index, metric))
        {
            return;
        }
        let sort = inspect_sort(
            original,
            metric,
            self.sort,
            self.device.is_none() && self.split_network,
        );
        if self.sortable(sort) && (self.sort != sort || selected.is_none()) {
            self.sort = sort;
            self.descending = true;
        }
        self.history.selected = Some(Inspection {
            index,
            metric,
            increases: if self.sortable(metric) {
                self.history.increases(index, metric)
            } else {
                Err("Device total only")
            },
        });
        self.searching = false;
        self.rebuild(true);
        cx.notify();
    }

    fn scrub(&mut self, drag: &ChartDrag, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = drag.bounds.get();
        let x = (window.mouse_position().x - bounds.left()) / bounds.size.width;
        if self.show_hardware {
            if let Some(index) = hardware::sample_at(&self.history.hardware_slots(), x) {
                self.inspect(drag.metric, index, cx);
            }
            return;
        }
        let slots = self.history.slots();
        let slot =
            unsafe { graphics::raster_plot_slot(drag.metric as u32 - 1, x.clamp(0., 1.).into()) };
        if let Some(index) = slots.iter().skip(slot).flatten().next() {
            self.inspect(drag.metric, *index, cx);
        }
    }

    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.terminal {
            return;
        }
        let k = &e.keystroke;
        if self.show_hardware {
            match k.key.as_str() {
                "left" | "right" | "space" if !k.modifiers.platform => {}
                "escape" if self.history.selected.is_some() => {}
                "escape" => return self.toggle_hardware(cx),
                "/" if !k.modifiers.platform => self.toggle_hardware(cx),
                "1" | "2" | "3" | "4" | "5" if k.modifiers.platform && k.modifiers.alt => {}
                _ => return,
            }
        }
        let replace = self.searching && self.select_all;
        if k.modifiers.platform {
            if !self.searching
                && self.selection.len() > 0
                && let Some(action) = ProcessAction::shortcut(k)
            {
                if !e.is_held {
                    self.selection_action(action, cx);
                }
                return;
            }
            match k.key.as_str() {
                "up" if !self.searching => return self.navigate("home", k.modifiers.shift, cx),
                "down" if !self.searching => return self.navigate("end", k.modifiers.shift, cx),
                "a" if self.searching => {
                    self.select_all = true;
                    cx.notify();
                    return;
                }
                "a" => return self.select_all_rows(cx),
                "c" | "x" if replace => {
                    cx.write_to_clipboard(ClipboardItem::new_string(self.query.clone()));
                    if k.key == "c" {
                        return;
                    }
                    self.query.clear();
                }
                "v" => {
                    if let Some(s) = cx.read_from_clipboard().and_then(|c| c.text()) {
                        self.searching = true;
                        if replace {
                            self.query.clear();
                        }
                        self.query
                            .push_str(s.lines().next().unwrap_or_default().trim());
                    }
                }
                "backspace" if k.modifiers == Modifiers::command() => self.query.clear(),
                "0" => return self.order(Column::Name, cx),
                "1" | "2" | "3" | "4" | "5" => {
                    let metric = METRICS[k.key.as_bytes()[0] as usize - b'1' as usize];
                    if k.modifiers.alt && !k.modifiers.shift && !k.modifiers.control {
                        return self.inspect_peak(metric, cx);
                    }
                    return self.order(metric, cx);
                }
                "6" if self.device.is_none() && self.split_network => {
                    return self.order(Column::Upload, cx);
                }
                _ => return,
            }
        } else if !k.modifiers.control {
            match k.key.as_str() {
                "escape" if !self.searching && self.selection.len() > 0 => {
                    self.selection = Selection::default();
                    cx.notify();
                    return;
                }
                "escape" if self.history.selected.is_some() && !self.searching => {
                    self.history.resume();
                }
                "escape" => {
                    self.query.clear();
                    self.searching = false;
                }
                "enter" if self.searching || self.selection.len() == 0 => {
                    if !e.is_held && !self.rows.is_empty() {
                        self.select_all = false;
                        self.navigate("home", false, cx);
                    }
                    return;
                }
                "enter" | "f10" if !self.searching && (k.key == "enter" || k.modifiers.shift) => {
                    if e.is_held {
                        return;
                    }
                    let size = window.viewport_size();
                    return self.selection_action(
                        ProcessAction::Menu(point(size.width / 2., size.height / 2.)),
                        cx,
                    );
                }
                "home" | "end" if !self.searching => {
                    return self.navigate(&k.key, k.modifiers.shift, cx);
                }
                "up" | "down" => return self.navigate(&k.key, k.modifiers.shift, cx),
                "left" | "right" if !self.searching && self.selection.len() == 0 => {
                    let i = self.history.index();
                    let metric = self
                        .history
                        .selected
                        .as_ref()
                        .map_or(self.sort, |point| point.metric);
                    if k.key == "left" {
                        return self.inspect(metric, i.saturating_sub(1), cx);
                    }
                    if i + 1 < self.history.frames.len() {
                        return self.inspect(metric, i + 1, cx);
                    }
                    self.history.resume();
                }
                "left" | "right" if !self.searching => {
                    return self.navigate(&k.key, k.modifiers.shift, cx);
                }
                "backspace" if replace => self.query.clear(),
                "backspace" => {
                    self.query.pop();
                }
                "/" if !self.searching => self.searching = true,
                "space" if !self.searching => return self.pause(cx),
                "tab" => {
                    self.filter = self.filter.cycle(k.modifiers.shift);
                }
                _ => {
                    let Some(s) = &k.key_char else { return };
                    if s.chars()
                        .any(|c| c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c))
                    {
                        return;
                    }
                    if replace {
                        self.query.clear();
                    }
                    self.searching = true;
                    self.query.push_str(s);
                }
            }
        }
        self.select_all = false;
        // A previous collapse must not hide the helper a new search matched.
        if self.searching {
            self.expanded.retain(|_, open| *open);
        }
        self.rebuild(true);
        cx.notify();
    }

    fn toggle_hardware(&mut self, cx: &mut Context<Self>) {
        if self.device.is_some() {
            return;
        }
        self.show_hardware = !self.show_hardware;
        self.searching = false;
        self.selection = Selection::default();
        if self.show_hardware {
            // The native chart and number layers outlive their GPUI cards.
            for plot in self.plots() {
                unsafe { graphics::raster_clear_plot(plot.metric as u32 - 1) };
            }
        }
        self.rebuild(false);
        cx.notify();
    }

    fn segments<const N: usize>(
        &self,
        labels: [&'static str; N],
        widths: [f32; N],
        active: usize,
        select: impl Fn(&mut Self, usize, &mut Context<Self>) + Copy + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let x = tween(
            window,
            (labels[0], 0usize),
            widths[..active].iter().sum(),
            self.motion,
        );
        let width = tween(window, (labels[0], 1usize), widths[active], self.motion);
        line()
            .flex_none()
            .p(px(2.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(0x2a2b2e))
            .bg(rgb(0x0d0e10))
            .relative()
            .child(
                div()
                    .absolute()
                    .left(px(2. + x))
                    .top(px(2.))
                    .w(px(width))
                    .h(px(23.))
                    .rounded(px(4.))
                    .bg(rgb(0x2b2c30))
                    .border_1()
                    .border_color(rgb(0x3b3c40))
                    .shadow(shadow()),
            )
            .children(
                labels
                    .into_iter()
                    .zip(widths)
                    .enumerate()
                    .map(|(i, (label, width))| {
                        line()
                            .id(label)
                            .justify_center()
                            .h(px(23.))
                            .w(px(width))
                            .cursor_pointer()
                            .text_color(rgb(if active == i { TEXT } else { SECONDARY }))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .hover(|s| s.text_color(rgb(TEXT)))
                            .on_click(cx.listener(move |v, _, _, cx| {
                                select(v, i, cx);
                            }))
                            .child(label)
                    }),
            )
    }

    fn title(&self, compact: bool, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let button = |id: &'static str| {
            line()
                .id(id)
                .h(px(25.))
                .gap(px(6.))
                .px(px(7.))
                .rounded(px(5.))
                .bg(rgb(0x252629))
                .border_1()
                .border_color(rgb(0x36373a))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(0x34363a)))
        };
        let fullscreen = window.is_fullscreen();
        let tight = self.device.is_none() && window.viewport_size().width < px(540.);
        let device = self
            .device
            .as_ref()
            .map_or("This Mac", |d| d.target.as_str());
        let time = self.history.time();
        let inspecting = time.is_some();
        let (status, color) = time
            .as_deref()
            .map_or_else(|| self.status(), |t| (t, SECONDARY));
        line()
            .h(px(45.))
            .child(readout(Some(if inspecting {
                format!("Raster, history at {status}. Command P returns to live.")
            } else {
                format!("Raster, {device}, {status}. Command D switches devices.")
            })))
            .flex_none()
            .pl(px(if fullscreen { 14. } else { 85. }))
            .pr(px(if compact { 10. } else { 14. }))
            .justify_between()
            .child(
                line()
                    .gap(px(if compact { 6. } else { 10. }))
                    .min_w_0()
                    .pr(px(6.))
                    .when(!fullscreen && !tight, |d| {
                        d.child(div().w(px(1.)).h(px(14.)).bg(rgb(BORDER)))
                    })
                    .when(!compact, |d| {
                        d.child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(15.))
                                .child("Raster"),
                        )
                    })
                    .child(
                        button("devices")
                            .min_w_0()
                            .max_w(px(265.))
                            .on_click(cx.listener(|v, _, _, cx| v.devices(false, cx)))
                            .child(self.icons.get(
                                if self.device.is_some() {
                                    "desktopcomputer"
                                } else {
                                    "laptopcomputer"
                                },
                                15.,
                                SECONDARY,
                            ))
                            .when(!tight, |d| {
                                d.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(12.))
                                        .child(SharedString::new(device)),
                                )
                                .child(self.icons.get(
                                    "chevron.down",
                                    10.,
                                    SECONDARY,
                                ))
                            }),
                    )
                    .when(self.device.is_none(), |d| {
                        let tab = if self.show_hardware {
                            "Hardware"
                        } else {
                            "Processes"
                        };
                        d.child(readout(Some(format!(
                            "{tab} tab, Command I switches between Processes and Hardware"
                        ))))
                        .child(self.segments(
                            ["Processes", "Hardware"],
                            if tight { [73., 69.] } else { [89., 85.] },
                            usize::from(self.show_hardware),
                            |v, index, cx| {
                                if v.show_hardware != (index == 1) {
                                    v.toggle_hardware(cx);
                                }
                            },
                            window,
                            cx,
                        ))
                    })
                    .when_some(self.history.current().filter(|_| !compact), |d, r| {
                        if let Some(device) = &self.device {
                            let os = if device.windows { "Windows" } else { "Linux" };
                            return d.child(caption(
                                format!("{os}  ·  {} cores", r.machine.cores),
                                12.,
                                MUTED,
                            ));
                        }
                        d.when(
                            window.viewport_size().width >= px(820.) && !self.show_hardware,
                            |d| {
                                d.child(caption(
                                    format!("{}  ·  {} cores", r.machine.chip(), r.machine.cores),
                                    12.,
                                    SECONDARY,
                                ))
                            },
                        )
                    }),
            )
            .child(
                line()
                    .gap(px(if compact { 5. } else { 9. }))
                    .flex_none()
                    .when_some(self.device.as_ref(), |d, device| {
                        let (icon, label) = if self.terminal {
                            ("list.bullet", "Processes")
                        } else {
                            ("terminal", if device.tmux() { "tmux" } else { "Terminal" })
                        };
                        d.child(
                            button("terminal")
                                .tooltip(tip(cx, Detail::Terminal))
                                .on_click(cx.listener(|v, _, _, cx| v.toggle_terminal(cx)))
                                .child(readout(Some(format!("{label}, Command J"))))
                                .child(self.icons.get(icon, 14., SECONDARY))
                                .when(!compact, |d| d.child(div().text_size(px(12.)).child(label))),
                        )
                    })
                    .when(!tight || !inspecting, |d| {
                        d.child(if inspecting {
                            self.icons.get("clock.arrow.circlepath", 14., color)
                        } else {
                            dot(color)
                        })
                    })
                    .child(caption(SharedString::new(status), 12., SECONDARY))
                    .child(
                        line()
                            .id("pause")
                            .when(!compact, |d| d.ml(px(4.)))
                            .justify_center()
                            .w(px(tween(
                                window,
                                "live-width",
                                if inspecting && !tight { 59. } else { 29. },
                                self.motion,
                            )))
                            .overflow_hidden()
                            .gap(px(5.))
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(rgb(0x28292d))
                            .border_1()
                            .border_color(rgb(0x3c3e42))
                            .shadow(shadow())
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x36373b)))
                            .on_click(cx.listener(|v, _, _, cx| v.pause(cx)))
                            .tooltip(tip(cx, Detail::Pause))
                            .child(self.icons.get(
                                if inspecting || self.sampling.is_none() {
                                    "play.fill"
                                } else {
                                    "pause.fill"
                                },
                                if inspecting { 9. } else { 11. },
                                if inspecting { GREEN } else { TEXT },
                            ))
                            .when(inspecting && !tight, |d| {
                                d.child(div().text_size(px(12.)).child("Live"))
                            }),
                    ),
            )
    }

    fn card(
        &self,
        drag: ChartDrag,
        slots: &[Option<usize>],
        selected: Option<usize>,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let metric = drag.metric;
        let color = metric.color();
        let frames = &self.history.frames;
        let report = self.history.current();
        let network = metric == Column::Network;
        let (mut text, unit) = if network {
            (network_card_text(report.and_then(|r| r.system.network)), "")
        } else {
            report.map_or_else(|| ("—".into(), ""), |r| metric.display(r.system, true))
        };
        let memory = report.filter(|_| metric == Column::Memory);
        let mut warnings = Vec::new();
        let mut samples = Vec::with_capacity(slots.len());
        let mut secondary = Vec::with_capacity(if network { slots.len() } else { 0 });
        let mut peak = 0f32;
        for &slot in slots {
            let frame = slot.map(|i| &frames[i]);
            if memory.is_some()
                && let Some(frame) = frame
            {
                let pressure = frame.machine.pressure();
                if matches!(pressure, Pressure::Warning | Pressure::Critical) {
                    warnings.push((samples.len(), pressure.color()));
                }
            }
            if network {
                let (rx, tx) = frame
                    .and_then(|r| r.system.network)
                    .map_or((-1., -1.), |[rx, tx]| (rx as f32, tx as f32));
                samples.push(rx);
                secondary.push(tx);
            } else {
                let value = frame
                    .and_then(|r| metric.value(r.system))
                    .map_or(-1., |v| v as f32);
                samples.push(value);
                peak = peak.max(value);
            }
        }
        if network {
            scale_network_series(&mut samples, &mut secondary, self.relative_network_graph);
        } else {
            let max = match metric {
                Column::Memory => report.map_or(1., |r| r.machine.ram as f32),
                Column::Cpu | Column::Gpu => (peak * 1.15).clamp(30., 100.),
                _ => (peak * 1.1).max(1.),
            };
            normalize_series(&mut samples, max);
        }
        let pressure = memory
            .filter(|_| self.device.is_none())
            .map(|r| r.machine.pressure());
        if let Some(r) = memory {
            let gb = r.machine.ram as f64 / GIB;
            let precision = usize::from(self.device.is_some() && gb < 10.);
            write!(text, " / {gb:.precision$} GB").unwrap();
        } else if !network {
            text.push(' ');
            text.push_str(unit);
        }
        let live = self.motion
            && self.sampling.is_some()
            && !self.refreshing
            && self.history.selected.is_none();
        let active = self
            .history
            .selected
            .as_ref()
            .is_some_and(|point| point.metric == metric);
        let plot = drag.clone();
        let mut description = if network {
            format!(
                "Network, {}",
                network_spoken(report.and_then(|r| r.system.network), false)
            )
        } else {
            format!("{} {text}", metric.label())
        };
        if let Some(p) = pressure {
            write!(description, ", memory pressure {}", p.label()).unwrap();
        }
        line()
            .flex_col()
            .items_start()
            .flex_1()
            .min_w_0()
            .when(metric == Column::Memory && self.device.is_none(), |d| {
                d.min_w(px(156.))
            })
            .h_full()
            .id(("card", metric as usize))
            .rounded(px(6.))
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(if active { color } else { 0x35363a }))
            .shadow(shadow())
            .overflow_hidden()
            .when(self.sortable(metric) || samples.len() > 1, |d| {
                d.cursor_pointer()
            })
            .hover(move |s| {
                s.bg(rgb(0x222326))
                    .border_color(rgb(if active { color } else { 0x4a4b50 }))
            })
            .on_click(cx.listener(move |v, event: &ClickEvent, window, cx| {
                if event.modifiers().alt {
                    v.inspect_peak(metric, cx);
                } else if v.history.frames.len() > 1
                    && event
                        .mouse_position()
                        .is_some_and(|p| plot.bounds.get().contains(&p))
                {
                    v.scrub(&plot, window, cx);
                } else {
                    v.order(metric, cx);
                }
            }))
            .when(samples.len() > 1, |d| {
                d.on_drag(drag.clone(), |_, _, _, cx| cx.new(|_| Empty))
            })
            .when(self.history.selected.is_none(), |d| {
                d.tooltip(tip(cx, Detail::Chart(metric)))
            })
            .child(readout(Some(description)))
            .child(
                line()
                    .w_full()
                    .flex_none()
                    .pt(px(if compact { 7. } else { 10. }))
                    .px(px(11.))
                    .gap(px(6.))
                    .child(self.icons.get(metric.symbol(), 15., color))
                    .child(caption(metric.label(), 13., 0xd2d3d8).font_weight(FontWeight::MEDIUM))
                    .when_some(pressure, |d, p| {
                        let color = if p == Pressure::Normal {
                            SECONDARY
                        } else {
                            p.color()
                        };
                        d.child(
                            line()
                                .flex_1()
                                .justify_end()
                                .gap(px(4.))
                                .child(dot(p.color()))
                                .child(caption(p.label(), 11., color)),
                        )
                    }),
            )
            .child(graphics::number(metric, text, compact, live))
            .child(graph(
                drag,
                samples,
                network.then_some((BLUE, secondary)),
                frames.back().map_or(0., |r| r.machine.uptime()),
                live,
                selected,
                warnings,
            ))
    }

    fn cards(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let height = if compact { 86. } else { 112. };
        let gap = if compact { 7. } else { 9. };
        let slots = self.history.slots();
        let plots = self.plots();
        let (first, second) = plots.split_at(if compact { 2 } else { plots.len() });
        let selected = self
            .history
            .selected
            .as_ref()
            .and_then(|point| slots.iter().position(|slot| *slot == Some(point.index)));
        div()
            .flex()
            .flex_col()
            .gap(px(gap))
            .px(px(if compact { 10. } else { 14. }))
            .flex_none()
            .children(
                [first, second]
                    .into_iter()
                    .filter(|chunk| !chunk.is_empty())
                    .map(|chunk| {
                        line().h(px(height)).gap(px(gap)).children(
                            chunk
                                .iter()
                                .map(|d| self.card(d.clone(), &slots, selected, compact, cx)),
                        )
                    }),
            )
    }

    fn changes(&self, point: &Inspection, width: f32) -> Div {
        let metric = point.metric;
        let color = metric.color();
        let row = line()
            .flex_none()
            .h(px(31.))
            .px(px(if width < 700. { 12. } else { 17. }))
            .gap(px(8.))
            .text_size(px(12.))
            .text_color(rgb(SECONDARY))
            .child(self.icons.get("arrow.up.right", 13., color))
            .child(div().text_color(rgb(color)).child(metric.label()));
        let changes = match &point.increases {
            Ok(values) => values,
            Err(message) => {
                return row
                    .child(*message)
                    .child(readout(Some(format!("{} · {message}", metric.label()))));
            }
        };
        let heading = format!("over {}s", changes.seconds);
        let mut spoken = format!("Largest {} increases {heading}", metric.label());
        let mut row = row.child(heading);
        if changes.groups.is_empty() {
            spoken.push_str(", no measured increases");
            row = row.child("No measured increases");
        }
        let limit = match width {
            ..575. => 1,
            ..790. => 2,
            _ => 3,
        };
        for (name, change) in changes.groups.iter().take(limit) {
            let (number, unit) = metric.format_value(*change, false);
            let unit = if matches!(metric, Column::Cpu | Column::Gpu) {
                "pts"
            } else {
                unit
            };
            let sign = if number.starts_with('<') { "" } else { "+" };
            let delta = format!("{sign}{number} {unit}");
            write!(spoken, ", {name} {delta}").unwrap();
            row = row.child(
                line()
                    .min_w_0()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_none()
                            .mx(px(5.))
                            .w(px(1.))
                            .h(px(12.))
                            .bg(rgb(BORDER)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(TEXT))
                            .child(SharedString::new(name.as_str())),
                    )
                    .child(div().flex_none().text_color(rgb(color)).child(delta)),
            );
        }
        row.child(readout(Some(spoken)))
    }

    fn toolbar(&self, narrow: bool, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let remote = self.device.is_some();
        let tabs = [
            (Filter::All, "All"),
            (Filter::Apps, if remote { "User" } else { "Apps" }),
            (
                Filter::Background,
                if remote { "System" } else { "Background" },
            ),
        ];
        let widths = if remote {
            [40., 49., 66.]
        } else if narrow {
            [35., 47., 89.]
        } else {
            [41., 54., 98.]
        };
        let active = self.filter as usize;

        let focus = tween(
            window,
            "search-focus",
            self.searching as u8 as f32,
            self.motion,
        );
        let filter = tabs[active].1;
        let empty = self.query.is_empty();
        let search_text = match (empty, narrow) {
            (true, true) => SharedString::from("Search"),
            (true, false) => SharedString::from("Search name or PID"),
            _ => SharedString::new(self.query.as_str()),
        };
        let caret = || div().h(px(15.)).w(px(1.)).bg(rgb(BLUE));
        line()
            .h(px(49.))
            .child(readout(Some(format!(
                "{filter}, search {}, sorted by {} {}",
                if empty { "empty" } else { &self.query },
                self.sort.label(),
                if self.descending {
                    "descending"
                } else {
                    "ascending"
                }
            ))))
            .px(px(if narrow { 10. } else { 14. }))
            .justify_between()
            .gap(px(10.))
            .flex_none()
            .child(self.segments(
                tabs.map(|(_, name)| name),
                widths,
                active,
                move |v, index, cx| {
                    v.filter = tabs[index].0;
                    v.searching = false;
                    v.rebuild(true);
                    cx.notify();
                },
                window,
                cx,
            ))
            .child(
                line()
                    .id("search")
                    .w(px(200.))
                    .min_w_0()
                    .h(px(28.))
                    .px(px(8.))
                    .gap(px(7.))
                    .rounded(px(5.))
                    .bg(rgb(0x1a1b1e))
                    .cursor_text()
                    .border_1()
                    .border_color(
                        Hsla::from(rgb(BORDER)).blend(Hsla::from(rgb(BLUE)).opacity(focus)),
                    )
                    .on_click(cx.listener(|v, _, _, cx| {
                        v.searching = true;
                        v.select_all = false;
                        cx.notify();
                    }))
                    .on_mouse_down_out(cx.listener(|v, _, _, cx| {
                        if v.searching {
                            v.searching = false;
                            v.select_all = false;
                            cx.notify();
                        }
                    }))
                    .child(self.icons.get("magnifyingglass", 13., MUTED))
                    .child(
                        line()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_size(px(12.))
                            .when(empty && self.searching, |d| d.child(caret()))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(rgb(if empty { MUTED } else { TEXT }))
                                    .when(self.searching && self.select_all && !empty, |d| {
                                        d.bg(rgb(0x315684))
                                    })
                                    .child(search_text),
                            )
                            .when(!empty && self.searching && !self.select_all, |d| {
                                d.child(caret())
                            }),
                    )
                    .when(empty && !narrow, |d| d.child(caption("⌘ F", 11., MUTED)))
                    .when(!empty, |d| {
                        d.child(
                            line()
                                .id("clear")
                                .size(px(16.))
                                .cursor_pointer()
                                .justify_center()
                                .child(self.icons.get("xmark.circle.fill", 13., MUTED))
                                .on_click(cx.listener(|v, _, _, cx| {
                                    cx.stop_propagation();
                                    v.query.clear();
                                    v.searching = false;
                                    v.rebuild(true);
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn header(&self, columns: &[Column], width: f32, compact: bool, cx: &mut Context<Self>) -> Div {
        let sorted = self.sort;
        line()
            .h(px(28.))
            .flex_none()
            .px(px(if compact { 10. } else { 17. }))
            .bg(rgb(0x191a1d))
            .border_y_1()
            .border_color(rgb(0x2a2b2e))
            .text_size(px(12.))
            .children(std::iter::once(&Column::Name).chain(columns).map(|&m| {
                let active = sorted == m;
                let name = m == Column::Name;
                line()
                    .id(("heading", m as usize))
                    .h_full()
                    .gap(px(6.))
                    .cursor_pointer()
                    .text_color(rgb(if active { m.color() } else { SECONDARY }))
                    .font_weight(FontWeight::MEDIUM)
                    .hover(|s| s.text_color(rgb(TEXT)))
                    .when(name, |d| d.flex_1().pl(px(if compact { 0. } else { 17. })))
                    .when(!name, |d| d.w(px(width)).justify_end())
                    .on_click(cx.listener(move |v, _, _, cx| v.order(m, cx)))
                    .child(m.label())
                    .when(active, |d| {
                        d.child(self.icons.get(
                            if self.descending {
                                "arrow.down"
                            } else {
                                "arrow.up"
                            },
                            10.,
                            m.color(),
                        ))
                    })
            }))
    }

    fn row(
        &self,
        index: usize,
        columns: &[Column],
        width: f32,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (group_index, child_index) = self.rows[index];
        let report = &self.history.frames[self.history.index()];
        let group = &report.groups[group_index];
        let report = report.clone();
        let child = child_index.map(|j| &group.members[j]);
        let expanded = expanded(&self.rows, index);
        let stopped = child.map_or_else(|| group.members.iter().any(|p| p.stopped), |p| p.stopped);
        let multi = group.members.len() > 1 && child.is_none();
        let name = child.map_or_else(|| group.name(), |p| p.name());
        let usage = child.map_or(group.usage, |p| p.usage);
        let pid = child.unwrap_or(&group.members[0]).pid;
        let selected = self
            .selection
            .contains(&report, self.rows[index], &self.search);
        let partial = multi
            && !selected
            && self
                .selection
                .includes(&report, self.rows[index], &self.search);
        let mut spoken = self.detail(Detail::Cell(index, Column::Name));
        spoken.reserve(24 + columns.len() * 20);
        if multi {
            spoken.push_str(if expanded {
                ", expanded"
            } else {
                ", collapsed"
            });
        }
        if selected {
            spoken.push_str(", selected");
        } else if partial {
            spoken.push_str(", partially selected");
        }
        let key = group.key.clone();
        let id = child.map_or_else(
            || ElementId::from(SharedString::new(key.clone())),
            |p| ElementId::from(("pid", p.pid as usize)),
        );
        let animate = self.motion && window.is_window_active() && self.history.selected.is_none();
        let value_width = match self.sort {
            Column::Cpu | Column::Gpu => 55.,
            Column::Memory => 60.,
            Column::Network => 74.,
            _ => 69.,
        };
        let has_meter = child.is_none()
            && width
                >= value_width
                    + if self.sort == Column::Network {
                        43.
                    } else {
                        47.
                    }
            && self.peak > 0.;
        let (shift, level) = window.with_id(id.clone(), |window| {
            let shift = graphics::rank_offset(window, index, animate);
            let level = if has_meter {
                let share = self.sort.value(usage).unwrap_or_default() / self.peak;
                tween(window, "meter", share as f32 * 10., animate)
            } else {
                0.
            };
            (shift, level)
        });
        let height = if compact { 30. } else { 32. };
        let label = line()
            .flex_1()
            .min_w_0()
            .gap(px(7.))
            .pr(px(6.))
            .child(
                line()
                    .flex_none()
                    .w(px(if child.is_some() { 32. } else { 10. }))
                    .justify_end()
                    .when(multi, |d| {
                        d.child(self.icons.get(
                            if expanded {
                                "chevron.down"
                            } else {
                                "chevron.right"
                            },
                            10.,
                            MUTED,
                        ))
                    })
                    .when(child.is_some(), |d| {
                        d.child(self.icons.get("arrow.turn.down.right", 11., MUTED))
                    }),
            )
            .when(child.is_none(), |d| {
                d.child(if key.ends_with(".app") && key.starts_with('/') {
                    self.icons.app(&key, window, cx)
                } else {
                    line().size(px(21.)).flex_none().justify_center().child(
                        line()
                            .size(px(17.))
                            .rounded(px(4.))
                            .bg(rgb(0x28292d))
                            .border_1()
                            .border_color(rgb(0x383a3f))
                            .justify_center()
                            .child(self.icons.get("terminal", 13., SECONDARY)),
                    )
                })
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(if child.is_some() { SECONDARY } else { TEXT }))
                    .font_weight(if child.is_some() {
                        FontWeight::NORMAL
                    } else {
                        FontWeight::MEDIUM
                    })
                    .child(SharedString::new(name)),
            )
            .when(stopped, |d| {
                d.child(self.icons.get("pause.circle.fill", 14., 0xffc170))
            })
            .when(multi || child.is_some() || self.device.is_some(), |d| {
                let count = if multi {
                    group.members.len().to_string()
                } else if child.is_none() {
                    format!("PID {pid}")
                } else {
                    pid.to_string()
                };
                d.child(caption(count, 11., MUTED).flex_none())
            });
        let content = line()
            .id(id)
            .relative()
            .top(px(shift * height))
            .opacity(1. - shift.abs() * 0.65)
            .h_full()
            .bg(rgb(BG))
            .w_full()
            .px(px(if compact { 10. } else { 17. }))
            .border_b_1()
            .border_color(rgb(0x212225))
            .text_size(px(if compact { 12. } else { 12.5 }))
            .when(child.is_some(), |d| d.bg(rgb(0x101113)))
            .when(multi && expanded, |d| d.bg(rgb(0x202126)))
            .hover(|s| s.bg(rgb(0x24262a)))
            .when(partial, |d| d.bg(rgb(0x192535)))
            .when(selected, |d| d.bg(rgb(0x233550)))
            .when(multi, |d| d.cursor_pointer())
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let report = report.clone();
                    move |v, e: &MouseDownEvent, _, cx| {
                        if v.rows.get(index) == Some(&(group_index, child_index)) {
                            v.row_action(
                                report.clone(),
                                index,
                                ProcessAction::Menu(e.position),
                                cx,
                            );
                        }
                    }
                }),
            )
            .on_click(cx.listener(move |v, e: &ClickEvent, _, cx| {
                if v.rows.get(index) != Some(&(group_index, child_index))
                    || !v
                        .history
                        .frames
                        .get(v.history.index())
                        .is_some_and(|current| Arc::ptr_eq(current, &report))
                {
                    return;
                }
                let mods = e.modifiers();
                if multi && !mods.platform && !mods.shift {
                    v.toggle_group(key.clone(), expanded, cx);
                } else {
                    v.select_row(index, mods, cx);
                }
            }))
            .child(
                label
                    .id("label")
                    .tooltip(tip(cx, Detail::Cell(index, Column::Name))),
            )
            .children(columns.iter().map(|&m| {
                let value = m.value(usage);
                let active = self.sort == m;
                let color = if value.is_none_or(|n| n == 0.) {
                    MUTED
                } else if active {
                    TEXT
                } else {
                    0xc4c5cc
                };
                let partial = multi && group.partial(m);
                let cell = if m == Column::Network {
                    write!(
                        spoken,
                        ", Network {}",
                        network_spoken(usage.network, partial)
                    )
                    .unwrap();
                    network_cell(usage, partial, color, compact)
                } else {
                    let text = m.cell_text(usage, partial);
                    write!(spoken, ", {} {text}", m.label()).unwrap();
                    div().text_right().child(text)
                };
                line()
                    .id(("cell", m as usize))
                    .justify_end()
                    .w(px(width))
                    .h_full()
                    .tooltip(tip(cx, Detail::Cell(index, m)))
                    .text_color(rgb(color))
                    .when(active && has_meter && value.is_some(), |d| {
                        d.child(meter(level, m.color()))
                    })
                    .child(cell.when(active && has_meter, |d| d.w(px(value_width))))
            }))
            .child(readout(Some(spoken)));
        div().w_full().h(px(height)).child(content)
    }

    fn footer(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        line()
            .px(px(if compact { 10. } else { 16. }))
            .h(px(29.))
            .flex_none()
            .justify_between()
            .border_t_1()
            .border_color(rgb(0x2a2b2e))
            .bg(rgb(0x191a1c))
            .text_color(rgb(SECONDARY))
            .text_size(px(11.5))
            .when_some(self.history.current(), |d, r| {
                let m = r.machine;
                let actions = !self.terminal && !self.searching && self.selection.len() > 0;
                let status = if self.show_hardware {
                    "Drag a chart to rewind".to_owned()
                } else if self.terminal {
                    if self.device.as_ref().is_some_and(remote::Device::tmux) {
                        "tmux  ·  raster".into()
                    } else {
                        "SSH shell".into()
                    }
                } else if actions {
                    format!("{} selected", self.selection.len())
                } else if !r.network_ok && self.device.is_none() {
                    "App network unavailable".into()
                } else if !self.query.is_empty() || self.filter != Filter::All {
                    let n = self.rows.iter().filter(|(_, j)| j.is_none()).count();
                    format!("{n} {}", if n == 1 { "result" } else { "results" })
                } else if compact {
                    format!("{} processes", r.count)
                } else if self.device.is_some() {
                    format!("{} groups   ·   {} processes", r.groups.len(), r.count)
                } else {
                    let count = r.groups.iter().filter(|g| g.app).count();
                    format!("{count} apps   ·   {} processes", r.count)
                };
                let mut details = Vec::new();
                if m.swap < u64::MAX {
                    details.push(format!("Swap  {:.1} GB", m.swap as f64 / GIB));
                }
                if !compact && m.available < u64::MAX {
                    details.push(format!("{:.1} GB free", m.available as f64 / 1e9));
                }
                let mut summary = format!("{status}, {}", details.join(", "));
                if m.battery >= 0 {
                    write!(summary, ", Battery {}%", m.battery).unwrap();
                }
                let select_all = !self.terminal
                    && !self.show_hardware
                    && !self.query.trim().is_empty()
                    && self.rows.len() > 1;
                let status = line()
                    .id("selection-actions")
                    .gap(px(7.))
                    .child(status)
                    .when(actions || select_all, |d| {
                        d.cursor_pointer()
                            .text_color(rgb(BLUE))
                            .hover(|d| d.text_color(rgb(TEXT)))
                            .child(if actions {
                                "Actions  ↩"
                            } else {
                                "Select all"
                            })
                            .on_click(cx.listener(move |v, e: &ClickEvent, _, cx| {
                                if actions {
                                    v.selection_action(ProcessAction::Menu(e.position()), cx);
                                } else {
                                    v.select_all_rows(cx);
                                }
                            }))
                    });
                d.child(readout(Some(summary))).child(status).child(
                    line()
                        .gap(px(if compact { 10. } else { 17. }))
                        .children(details)
                        .when(m.battery >= 0, |d| {
                            d.child(
                                line()
                                    .gap(px(5.))
                                    .child(self.icons.get(
                                        match m.battery {
                                            0..=12 => "battery.0percent",
                                            13..=37 => "battery.25percent",
                                            38..=62 => "battery.50percent",
                                            63..=87 => "battery.75percent",
                                            _ => "battery.100percent",
                                        },
                                        20.,
                                        SECONDARY,
                                    ))
                                    .child(format!("{}%", m.battery)),
                            )
                        }),
                )
            })
    }
}

actions!(
    raster,
    [
        Quit,
        Settings,
        CheckUpdates,
        Shortcuts,
        Close,
        Hide,
        Minimize,
        Find,
        TogglePause,
        ToggleHardware,
        ToggleTerminal,
        Devices,
        AddDevice
    ]
);

impl Render for Raster {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.motion = !unsafe { graphics::raster_reduce_motion() };
        let w: f32 = window.viewport_size().width.into();
        let compact = w < 700.;
        let narrow = w < 540.;
        let processes = !self.terminal && !self.show_hardware;
        let split = self.device.is_none() && self.split_network;
        let columns: &'static [Column] = if !compact {
            match &self.device {
                None if split => &SPLIT_METRICS,
                None => &METRICS,
                Some(d) if d.windows => &METRICS[..2],
                Some(_) => &METRICS[..3],
            }
        } else if matches!(self.sort, Column::Download | Column::Upload) {
            &[Column::Download, Column::Upload]
        } else if self.sort == Column::Network {
            &[Column::Memory, Column::Network]
        } else if self.sort == Column::Gpu {
            &[Column::Memory, Column::Gpu]
        } else if self.sort == Column::Disk {
            &[Column::Memory, Column::Disk]
        } else {
            &[Column::Cpu, Column::Memory]
        };
        let width = if compact {
            (w * 0.215).clamp(80., 110.)
        } else if split {
            (w * 0.118).clamp(86., 155.)
        } else if self.device.is_none() {
            (w * 0.14).clamp(95., 175.)
        } else {
            (w * 0.153).clamp(105., 175.)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font(self.font.clone())
            .text_size(px(13.))
            .whitespace_nowrap()
            .track_focus(&self.focus)
            .on_action(cx.listener(|v, _: &Find, _, cx| {
                if v.terminal {
                    v.toggle_terminal(cx);
                }
                if v.show_hardware {
                    v.toggle_hardware(cx);
                }
                v.searching = true;
                v.select_all = !v.query.is_empty();
                cx.notify();
            }))
            .on_action(cx.listener(|v, _: &TogglePause, _, cx| v.pause(cx)))
            .on_action(cx.listener(|v, _: &ToggleHardware, _, cx| v.toggle_hardware(cx)))
            .on_action(cx.listener(|v, _: &ToggleTerminal, _, cx| v.toggle_terminal(cx)))
            .on_action(cx.listener(|v, _: &Devices, _, cx| v.devices(false, cx)))
            .on_action(cx.listener(|v, _: &AddDevice, _, cx| v.devices(true, cx)))
            .on_key_down(cx.listener(Self::key))
            .on_drag_move::<ChartDrag>(cx.listener(|v, e: &DragMoveEvent<ChartDrag>, w, cx| {
                v.scrub(&e.drag(cx).clone(), w, cx);
            }))
            // A fast drag can go straight from drag start to mouse up.
            .on_drop(cx.listener(Self::scrub))
            .child(self.title(compact, window, cx))
            .when(!self.show_hardware, |d| {
                d.child(self.cards(compact, cx))
                    .when_some(self.history.selected.as_ref(), |d, point| {
                        d.child(self.changes(point, w))
                    })
            })
            .when(processes, |d| {
                d.child(self.toolbar(narrow, window, cx))
                    .child(self.header(columns, width, compact, cx))
            })
            .when_some(self.error, |d, error| {
                let message = if self.sampling.is_none() {
                    format!(
                        "{error} · Press {} to retry",
                        if self.terminal { "⌘P" } else { "Space" }
                    )
                } else {
                    format!("{error} · Retrying…")
                };
                d.child(
                    line()
                        .h(px(32.))
                        .text_size(px(if narrow { 11. } else { 13. }))
                        .justify_center()
                        .text_color(rgb(0xffb48d))
                        .child(readout(Some(message.clone())))
                        .child(message),
                )
            })
            .when(self.terminal, |d| d.child(graphics::terminal()))
            .when_some(
                self.history.current().filter(|_| self.show_hardware),
                |d, r| d.child(self.hardware(r, compact, window, cx)),
            )
            .when(
                !self.terminal
                    && self.rows.is_empty()
                    && (processes || self.history.current().is_none()),
                |d| {
                    let message = if self.history.current().is_none() {
                        if self.device.is_some() && self.error.is_some() {
                            "Choose a device above to edit or reconnect"
                        } else if self.sampling.is_none() {
                            "Paused"
                        } else if self.device.is_some() {
                            "Connecting over SSH…"
                        } else if self.error.is_some() {
                            "Waiting for macOS…"
                        } else {
                            "Reading system usage…"
                        }
                    } else if self.query.is_empty() {
                        "No processes in this view"
                    } else {
                        "No matching apps or processes"
                    };
                    d.child(
                        line()
                            .flex_1()
                            .justify_center()
                            .text_color(rgb(SECONDARY))
                            .child(readout(Some(message.into())))
                            .child(message),
                    )
                },
            )
            .when(processes && !self.rows.is_empty(), |d| {
                let list = uniform_list(
                    "processes",
                    self.rows.len(),
                    cx.processor(move |v, range: std::ops::Range<usize>, window, cx| {
                        range
                            .map(|i| v.row(i, columns, width, compact, window, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(self.scroll.clone())
                .min_h_0()
                .flex_1();
                if self.motion && self.history.selected.is_none() {
                    d.child(list.with_animation(
                        ("filter", self.filter as usize),
                        Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                        |list, t| list.opacity(0.5 + 0.5 * t),
                    ))
                } else {
                    d.child(list)
                }
            })
            .child(self.footer(compact, cx))
            .child(readout(None))
    }
}

fn main() {
    cli::dispatch();
    let app = Application::new();
    app.on_reopen(|_| unsafe { graphics::raster_show_dashboard() });
    app.run(|cx: &mut App| {
        updates::init(cx);
        cx.on_action(|_: &Settings, _| unsafe { graphics::raster_settings() });
        cx.on_action(|_: &Shortcuts, _| unsafe { graphics::raster_shortcuts() });
        cx.on_action(|_: &Minimize, _| unsafe { graphics::raster_minimize() });
        cx.on_action(|_: &Close, cx| {
            if unsafe { graphics::raster_close_window() } {
                cx.hide();
            }
        });
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &Hide, cx| cx.hide());
        cx.bind_keys([
            KeyBinding::new("cmd-,", Settings, None),
            KeyBinding::new("cmd-/", Shortcuts, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-w", Close, None),
            KeyBinding::new("cmd-m", Minimize, None),
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("cmd-f", Find, None),
            KeyBinding::new("cmd-p", TogglePause, None),
            KeyBinding::new("cmd-i", ToggleHardware, None),
            KeyBinding::new("cmd-j", ToggleTerminal, None),
            KeyBinding::new("cmd-d", Devices, None),
            KeyBinding::new("cmd-shift-d", AddDevice, None),
        ]);
        cx.set_menus(vec![
            Menu {
                name: "Raster".into(),
                items: vec![
                    MenuItem::action("Settings…", Settings),
                    MenuItem::separator(),
                    MenuItem::action("Keyboard Shortcuts", Shortcuts),
                    MenuItem::action("Check for Updates…", CheckUpdates),
                    MenuItem::separator(),
                    MenuItem::action("Hide Raster", Hide),
                    MenuItem::separator(),
                    MenuItem::action("Quit Raster", Quit),
                ],
            },
            Menu {
                name: "View".into(),
                items: vec![
                    MenuItem::action("Devices", Devices),
                    MenuItem::action("Add Device…", AddDevice),
                    MenuItem::action("Toggle Remote Terminal", ToggleTerminal),
                    MenuItem::action("Switch Processes / Hardware", ToggleHardware),
                    MenuItem::separator(),
                    MenuItem::action("Find App or Process", Find),
                    MenuItem::action("Pause or Resume", TogglePause),
                ],
            },
            Menu {
                name: "Window".into(),
                items: vec![
                    MenuItem::action("Minimize", Minimize),
                    MenuItem::action("Close", Close),
                ],
            },
        ]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(844.), px(604.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(390.), px(426.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Raster".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(16.), px(16.))),
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| Raster::new(window, cx)),
        )
        .expect("unable to open Raster");
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::{Arc, Column, HISTORY, History, Inspection, Report, Sample, Usage, remote};

    fn reading(t: u64, memory: u64) -> Sample {
        let frame = serde_json::json!({
            "uptime": t, "cores": 2, "ram": 16384, "used": 8000,
            "cpu": [100*t,100*t], "disk":[200*t,100*t],
            "processes": [
                [1,"build",11,t*2,3000,[100*t,0],false],
                [2,"build",12,0,memory,[t*t,0],true],
                [3,"shell",13,0,t*2,null,true]
            ]
        });
        Sample::remote(frame.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn process_shortcuts_require_exact_modifiers_and_preserve_signal_intent() {
        use super::ProcessAction;
        use gpui::Keystroke;
        let action = |keys| match ProcessAction::shortcut(&Keystroke::parse(keys).unwrap()) {
            Some(ProcessAction::Shortcut(tag)) => Some(tag),
            _ => None,
        };
        for (keys, signal) in [
            ("cmd-s", libc::SIGSTOP),
            ("cmd-shift-s", libc::SIGCONT),
            ("cmd-t", libc::SIGTERM),
            ("cmd-delete", libc::SIGKILL),
            ("cmd-backspace", libc::SIGKILL),
        ] {
            assert_eq!(action(keys), Some(-signal), "{keys}");
        }
        for keys in [
            "s",
            "backspace",
            "cmd-ctrl-s",
            "cmd-alt-s",
            "cmd-shift-delete",
            "cmd-shift-t",
            "cmd-shift-alt-c",
        ] {
            assert_eq!(action(keys), None, "{keys}");
        }
        let copies = ["cmd-c", "cmd-shift-c", "cmd-alt-c"].map(|keys| action(keys).unwrap());
        assert!(copies.iter().all(|&tag| tag > 0));
        assert_eq!(std::collections::HashSet::from(copies).len(), 3);
    }

    #[test]
    fn reverse_tab_undoes_each_filter_change() {
        use super::Filter;
        for filter in [Filter::All, Filter::Apps, Filter::Background] {
            assert!(filter.cycle(true) != filter);
            assert!(filter.cycle(true).cycle(false) == filter);
        }
    }

    fn grouped_processes() -> Report {
        let sample = serde_json::json!({
            "uptime": 100, "cores": 2, "ram": 16384, "used": 8000, "cpu": [100,100],
            "processes": [
                [1, "build", 11, 0, 3000, null, true],
                [2, "build", 12, 0, 1000, null, true],
                [3, "shell", 13, 0, 2000, null, true]
            ]
        });
        let mut report = Sample::remote(sample.to_string().as_bytes())
            .unwrap()
            .report(None);
        report.groups.sort_by_key(|g| g.name().to_owned());
        report
    }

    #[test]
    fn multiple_selection_tracks_processes_through_sort_refresh_and_pid_reuse() {
        use super::{Search, Selection};
        use gpui::Modifiers;

        let mut report = grouped_processes();
        let rows = [(0, None), (0, Some(0)), (0, Some(1)), (1, None)];
        let search = Search::new("");
        let mut selection = Selection::default();
        selection.select(&report, &rows, &search, 1, Modifiers::default());
        selection.select(&report, &rows, &search, 3, Modifiers::command());
        assert_eq!(selection.len(), 2);
        assert!(!selection.contains(&report, rows[0], &search));
        assert!(selection.contains(&report, rows[1], &search));
        selection.select(&report, &rows, &search, 1, Modifiers::command());
        assert_eq!(selection.targets(&report)[0].pid, 3);

        let reordered = [rows[3], rows[0], rows[2], rows[1]];
        selection.refresh(&report, &reordered, &search);
        assert_eq!(selection.index(&report, &reordered), Some(0));
        selection.select(&report, &reordered, &search, 2, Modifiers::shift());
        assert_eq!(selection.len(), 2);
        assert!(!selection.includes(&report, rows[1], &search));
        selection.select(&report, &reordered, &search, 3, Modifiers::shift());
        assert_eq!(selection.len(), 3);
        selection.select(&report, &reordered, &search, 2, Modifiers::shift());
        assert_eq!(selection.len(), 2);
        report.groups[0].members[1].start += 1;
        selection.refresh(&report, &reordered, &search);
        assert_eq!(selection.len(), 1);
        assert_eq!(selection.targets(&report)[0].pid, 3);
    }

    #[test]
    fn collapsing_and_reopening_a_partial_group_keeps_the_selected_helpers() {
        use super::{Search, Selection};
        use gpui::Modifiers;
        let report = grouped_processes();
        let search = Search::new("");
        let open = [(0, None), (0, Some(0)), (0, Some(1)), (1, None)];
        let mut selection = Selection::default();
        selection.select(&report, &open, &search, 3, Modifiers::default());
        selection.select(&report, &open, &search, 1, Modifiers::command());
        let ids = |selection: &Selection| {
            selection
                .targets(&report)
                .iter()
                .map(|p| p.pid)
                .collect::<Vec<_>>()
        };
        let before = ids(&selection);
        assert_eq!(before.len(), 2);
        for rows in [&[open[0], open[3]][..], &open[..]] {
            selection.refresh(&report, rows, &search);
            assert_eq!(ids(&selection), before);
            assert!(selection.index(&report, rows).is_some());
            assert!(!selection.contains(&report, rows[0], &search));
        }
    }

    #[test]
    fn pasted_pids_exclude_names_with_the_same_digits() {
        use super::{Search, Selection};
        let mut report = grouped_processes();
        let group = &mut report.groups[0];
        group.key = "Editor 1".into();
        let sibling = group.members.iter_mut().find(|p| p.pid == 2).unwrap();
        sibling.path = "worker-1".into();
        assert!(Search::new("worker-1").matches(sibling));
        let one = Search::new("1");
        assert!(!one.group(group));
        assert_eq!(group.members.iter().filter(|p| one.matches(p)).count(), 1);
        let mut selection = Selection::default();
        selection.all(&report, &[(0, None), (1, None)], &Search::new("  3 1  3 "));
        let mut pids: Vec<_> = selection.targets(&report).iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, [1, 3]);
    }

    #[test]
    fn select_all_limits_helpers_to_matches_and_excludes_new_group_members() {
        use super::{Search, Selection};
        let mut report = grouped_processes();
        let group = &mut report.groups[0];
        group.members[0].path = "/bin/node".into();
        report.groups[1].members[0].path = "/opt/bin/node".into();
        let search = Search::new(" NoDe ");
        let mut selection = Selection::default();
        let rows = [(0, None), (0, Some(0)), (1, None)];
        selection.all(&report, &rows, &search);
        assert_eq!(selection.len(), 2);
        assert!(
            selection
                .targets(&report)
                .iter()
                .all(|p| p.name() == "node")
        );
        let by_pid = Search::new(&report.groups[0].members[1].pid.to_string());
        selection.all(&report, &rows[..1], &by_pid);
        assert_eq!(selection.len(), 1);
        assert_eq!(selection.targets(&report)[0].name(), "build");

        let search = Search::new("");
        selection.all(&report, &rows[..1], &search);
        let newcomer = report.groups[1].members.pop().unwrap();
        report.groups[0].members.push(newcomer);
        selection.refresh(&report, &rows[..1], &search);
        assert_eq!(selection.len(), 2);
        assert!(!selection.contains(&report, rows[0], &search));
        assert!(selection.targets(&report).iter().all(|p| p.pid != 3));
        selection.refresh(&report, &[], &search);
        assert!(selection.targets(&report).is_empty());
    }

    #[test]
    fn network_direction_formatting_and_dual_series_normalization() {
        use super::{network_card_text, network_spoken, network_summary, scale_network_series};
        assert_eq!(network_card_text(None), "—");
        assert_eq!(network_card_text(Some([0, 0])), "↓ 0 B/s\n↑ 0 B/s");
        assert_eq!(
            network_card_text(Some([3_400_000, 120_000])),
            "↓ 3.4 MB/s\n↑ 120 KB/s"
        );
        assert_eq!(network_summary(None, false), "—");
        assert_eq!(network_summary(Some([0, 0]), false), "0 B/s");
        assert_eq!(network_summary(Some([0, 0]), true), "≈0 B/s");
        assert_eq!(network_summary(Some([512, 0]), false), "↓ 512 B/s");
        assert_eq!(network_summary(Some([0, 2000]), false), "↑ 2.0 KB/s");
        assert_eq!(
            network_summary(Some([1_500_000, 50_000]), true),
            "≈↓ 1.5 MB/s  ↑ 50.0 KB/s"
        );
        assert_eq!(
            network_spoken(Some([1_500_000, 50_000]), false),
            "Download 1.5 MB/s, Upload 50.0 KB/s"
        );
        assert_eq!(
            network_spoken(Some([1_500_000, 50_000]), true),
            "Download about 1.5 MB/s, Upload about 50.0 KB/s"
        );
        assert_eq!(network_spoken(Some([0, 0]), true), "about 0 B/s");

        let mut down = [1_000_000., -1., 200_000.];
        let mut up = [10_000., -1., 5_000.];
        scale_network_series(&mut down, &mut up, true);
        assert!(down[1] < 0. && up[1] < 0.);
        assert!((down[0] - 1. / 1.1).abs() < 1e-5);
        assert!((up[0] - 0.01 / 1.1).abs() < 1e-5);

        let mut down = [1_000_000., -1., 200_000.];
        let mut up = [10_000., -1., 5_000.];
        scale_network_series(&mut down, &mut up, false);
        assert!(down[1] < 0. && up[1] < 0.);
        assert!((down[0] - 1. / 1.1).abs() < 1e-5);
        assert!((up[0] - 1. / 1.1).abs() < 1e-5);

        let usage = Usage {
            network: Some([4_000, 12_000]),
            ..Default::default()
        };
        assert_eq!(Column::Download.value(usage), Some(4_000.));
        assert_eq!(Column::Upload.value(usage), Some(12_000.));
        assert_eq!(Column::Download.cell_text(usage, false), "4.0 KB/s");
        assert_eq!(Column::Upload.cell_text(usage, true), "≈12.0 KB/s");
        assert_eq!(
            super::inspect_sort(Column::Upload, Column::Network, Column::Upload, true),
            Column::Upload
        );
        assert_eq!(
            super::inspect_sort(Column::Network, Column::Network, Column::Upload, true),
            Column::Upload
        );
        assert_eq!(
            super::inspect_sort(Column::Network, Column::Network, Column::Cpu, true),
            Column::Download
        );
        assert_eq!(
            super::inspect_sort(Column::Network, Column::Network, Column::Upload, false),
            Column::Network
        );

        let settings = gpui::Keystroke::parse("cmd-,").unwrap();
        assert!(settings.modifiers.platform && settings.key == ",");
    }

    #[test]
    fn cells_distinguish_tiny_partial_and_missing_readings() {
        let usage = Usage {
            cpu: Some(0.01),
            disk: Some([500, 500]),
            resident_only: true,
            memory: 1024,
            ..Default::default()
        };
        assert_eq!(Column::Cpu.cell_text(usage, false), "<0.1%");
        assert_eq!(Column::Memory.cell_text(usage, false), "≈1 KB");
        assert_eq!(Column::Disk.cell_text(usage, true), "≈1.0 KB/s");
        assert_eq!(Column::Network.cell_text(usage, false), "—");
    }

    #[test]
    fn spike_compares_increases_by_group_within_ten_seconds() {
        let mut history = History::default();
        let mut last = reading(1, 10);
        for t in 2..=14 {
            let next = reading(t, t * 10);
            history.record(next.report(Some(&last)).into());
            last = next;
        }
        assert!(history.increases(0, Column::Memory).is_err());
        let change = history.increases(12, Column::Memory).unwrap();
        assert_eq!(change.seconds, 10);
        assert_eq!(
            change.groups,
            [("build".into(), 100.), ("shell".into(), 20.)]
        );
        assert_eq!(
            history.increases(12, Column::Disk).unwrap().groups,
            [("build".into(), 20.)]
        );
        assert!(
            history
                .increases(12, Column::Cpu)
                .unwrap()
                .groups
                .is_empty()
        );
        Arc::get_mut(&mut history.frames[2])
            .unwrap()
            .groups
            .retain(|g| g.name() != "shell");
        assert_eq!(
            history.increases(12, Column::Memory).unwrap().groups[1].1,
            28.
        );
        for group in &mut Arc::get_mut(&mut history.frames[2]).unwrap().groups {
            group.usage.disk = None;
        }
        assert!(
            history
                .increases(12, Column::Disk)
                .unwrap()
                .groups
                .is_empty()
        );
    }

    #[test]
    fn gpu_peak_uses_device_load_and_compares_measured_app_time() {
        let mut history = History::default();
        for (t, load, time) in [(2, 10., Some(2.)), (3, 82., Some(14.5)), (4, 45., None)] {
            let mut r = reading(t, 100).report(Some(&reading(t - 1, 100)));
            r.system.gpu = Some(load);
            r.gpu_ok = time.is_some();
            let app = r.groups.iter_mut().find(|g| g.name() == "shell").unwrap();
            app.usage.gpu = time;
            app.members[0].usage.gpu = time;
            history.record(r.into());
        }
        assert_eq!(history.peak(Column::Gpu), Some(1));
        assert_eq!(
            history.increases(1, Column::Gpu).unwrap().groups,
            [("shell".into(), 12.5)]
        );
        assert_eq!(
            history.increases(2, Column::Gpu).err(),
            Some("App readings unavailable")
        );
    }

    #[test]
    fn peak_finds_the_start_of_a_spike_and_skips_missing_readings() {
        let mut history = History::default();
        assert_eq!(history.peak(Column::Cpu), None);
        for (i, used) in [100, 200, 1200, 1200, 200].into_iter().enumerate() {
            let t = i as u64 + 2;
            let mut r = reading(t, used).report(Some(&reading(t - 1, 100)));
            r.system.memory = used;
            history.record(r.into());
        }
        let index = history.peak(Column::Memory).unwrap();
        assert_eq!(index, 2);
        assert_eq!(
            history.increases(index, Column::Memory).unwrap().groups[0],
            ("build".into(), 1100.)
        );
        assert_eq!(history.peak(Column::Network), None);
        Arc::get_mut(&mut history.frames[0]).unwrap().system.cpu = None;
        assert_eq!(history.peak(Column::Cpu), Some(1));
    }

    #[test]
    fn switching_retains_history_but_never_compares_across_gaps() {
        let mut history = History::default();
        let mut host = remote::Device {
            target: "machine".into(),
            windows: false,
            on_switch: remote::OnSwitch::Monitor,
        };
        let report = |t| Arc::new(reading(t, t).report(Some(&reading(t - 1, t - 1))));
        history.record(report(2));
        history.switch(None, Some(&host), false);
        assert!(history.current().is_none());
        history.record(report(3));
        history.switch(Some(&host), None, false);
        history.record(report(120));
        assert_eq!(history.slots(), [Some(0), None, Some(1)]);
        assert!(history.increases(1, Column::Memory).is_err());
        history.record(report(121));
        assert_eq!(history.increases(2, Column::Memory).unwrap().seconds, 1);
        host.on_switch = remote::OnSwitch::Tmux;
        history.switch(None, Some(&host), false);
        assert_eq!(history.current().unwrap().machine.uptime(), 3.);
        history.switch(Some(&host), None, true);
        history.switch(None, Some(&host), false);
        assert!(history.current().is_none());
    }

    #[test]
    fn history_stays_fixed_while_live_samples_roll_over() {
        let mut history = History::default();
        let frame = |timestamp| {
            Arc::new(Report {
                timestamp,
                previous_tick: Some(0.),
                machine: unsafe { std::mem::zeroed() },
                system: Usage {
                    cpu: Some(1.),
                    ..Default::default()
                },
                groups: vec![],
                core_load: vec![],
                fans: vec![],
                count: 0,
                network_ok: true,
                gpu_ok: false,
            })
        };
        let minute = HISTORY as i64;
        for t in 0..=minute {
            history.record(frame(t));
        }
        history.selected = Some(Inspection {
            index: 0,
            metric: Column::Cpu,
            increases: history.increases(0, Column::Cpu),
        });
        for t in minute + 1..=minute * 2 + 1 {
            history.record(frame(t));
        }
        assert_eq!(history.current().unwrap().timestamp, 1);
        assert_eq!(history.incoming.len(), HISTORY);
        history.resume();
        assert_eq!(history.current().unwrap().timestamp, minute * 2 + 1);
        assert_eq!(history.frames.len(), HISTORY);
        assert_eq!(history.frames[0].timestamp, minute + 2);
        // A late tick can cross two wall-clock seconds without losing a sample.
        history.record(frame(minute * 2 + 3));
        assert_eq!(history.frames.len(), HISTORY);
        assert_eq!(history.frames[0].timestamp, minute + 3);
        history.record(frame(minute * 4));
        assert_eq!(history.frames.len(), 1);
    }
}
