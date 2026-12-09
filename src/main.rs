use std::io::IsTerminal;
use chrono::{DateTime, Local, LocalResult, TimeZone, Utc};
use log::{Level, LevelFilter, Metadata, Record, debug, error, info, warn};
use serde::Deserialize;
use serde_json::from_str;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{error::Error, fs, str, thread};
// Add plotters
use plotters::prelude::*;
use plotters::style::{Color, IntoFont, RGBAColor, RGBColor, TextStyle};

/// Configuration structure for the charts section of the config file
#[derive(Debug, Deserialize)]
struct ChartsConfig {
    directory: Option<String>,
}

/// Overall configuration structure
#[derive(Debug, Deserialize)]
struct Config {
    charts: Option<ChartsConfig>,
}

fn get_output_directory(config_path: &Path) -> Result<String, Box<dyn Error>> {
    let config_content = fs::read_to_string(config_path)?;
    let config: Config =
        toml::from_str(&config_content).map_err(|_| "invalid chart output configuration")?;

    // Check if the charts section exists and has a directory
    match config.charts {
        Some(charts_config) => match charts_config.directory {
            Some(dir) => Ok(dir),
            None => Err("Output directory not specified in [charts] section of config.toml".into()),
        },
        None => Err("[charts] section not found in config.toml".into()),
    }
}

// ─── Data Structures ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ChartRequest(
    #[serde(rename = "0")] pub String,
    #[serde(rename = "1")] pub String,
    #[serde(rename = "2")] pub ChartData,
);

fn parse_hex_color(hex: &str) -> RGBColor {
    let hex = hex.trim_start_matches('#');
    if hex.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        )
    {
        return RGBColor(r, g, b);
    }
    // Default to gray if parsing fails
    RGBColor(128, 128, 128)
}

fn candle_wick_color(volume_spike_candles: bool, candle_color: &str) -> RGBColor {
    if volume_spike_candles {
        parse_hex_color(candle_color)
    } else {
        RGBColor(70, 70, 70)
    }
}

fn price_study_label(volume_spike_candles: bool, grouped: bool) -> &'static str {
    if volume_spike_candles {
        "Volume spikes · BB (20, 2)"
    } else if grouped {
        "SCMR · BB (20, 2) · grouped bars use the final hour's reading"
    } else {
        "SCMR · BB (20, 2)"
    }
}

/// Parse hex color with alpha channel support (e.g., "#FF000020")
fn parse_hex_color_with_alpha(hex: &str) -> RGBAColor {
    let hex = hex.trim_start_matches('#');
    if hex.len() == 8 {
        // #RRGGBBAA format
        if let (Ok(r), Ok(g), Ok(b), Ok(a)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
            u8::from_str_radix(&hex[6..8], 16),
        ) {
            return RGBAColor(r, g, b, a as f64 / 255.0);
        }
    } else if hex.len() == 6 {
        // #RRGGBB format - default 30% opacity
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            return RGBAColor(r, g, b, 0.3);
        }
    }
    // Default to semi-transparent gray if parsing fails
    RGBAColor(128, 128, 128, 0.3)
}

#[derive(Debug, Deserialize, Clone)]
pub struct ChartData {
    #[serde(default)]
    pub alert_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub position_summary: Option<[(String, String); 3]>,
    pub ticker: String,
    pub timeframe: String,
    /// Display prices in the instrument's native quote units and preserve fractional prices.
    #[serde(default)]
    pub native_quote_prices: bool,
    #[serde(default)]
    pub volume_spike_candles: bool,
    /// The caller owns delivery and waits for the finished image.
    #[serde(default)]
    pub render_only: bool,
    /// Columns describing the data. Typically something like:
    /// `["timestamp", "open", "high", "low", "close", "volume"]`
    pub cols: Vec<String>,
    /// Each inner `Vec<f64>` is a row of candle data: [timestamp_millis, open, high, low, close, volume]
    pub data: Vec<Vec<f64>>,
    /// Colors for each candle, e.g. `["#FF0000", "#00FF00", ...]`
    pub candle_colors: Vec<String>,
    /// Optional colors for each volume bar, e.g. `["#FF0000", "#00FF00", ...]`
    #[serde(default)]
    pub volume_colors: Option<Vec<String>>,
    #[serde(default)]
    pub studies: Option<ChartStudies>,
    pub plots: Plots,
    pub desc: String,
    /// Optional chat ID for telegram message
    #[serde(default)]
    pub chat_id: Option<i64>,
    /// Optional subscriber list name for telegram message
    #[serde(default)]
    pub subscriber_list: Option<String>,
    /// Optional unique image filename to prevent race condition overwrites
    #[serde(default)]
    pub image_filename: Option<String>,
    /// Telegram album batching: shared id across photos that should arrive
    /// in a single sendMediaGroup call. Forwarded verbatim to corky-telegram.
    /// Default None preserves legacy single-photo behaviour.
    #[serde(default)]
    pub media_group_id: Option<String>,
    /// Expected total photos in the album (e.g. 2 for primary+wide).
    #[serde(default)]
    pub media_group_size: Option<u32>,
    /// 0-indexed position within the album. The photo at index 0 carries the
    /// caption; other indices have empty captions per Telegram convention.
    #[serde(default)]
    pub media_group_index: Option<u32>,
}

/// Marker to be drawn on the chart (e.g., signal indicators)
#[derive(Debug, Deserialize, Clone)]
pub struct Mark {
    #[serde(default)]
    pub shape: Option<String>,
    /// Timestamp in milliseconds (candle timestamp)
    pub time: i64,
    /// "above" or "below" the candle
    pub position: String,
    /// Hex color "#RRGGBB"
    pub color: String,
    /// Optional label text (e.g., "4h")
    #[serde(default)]
    pub text: Option<String>,
    /// Relative size (default 1.0)
    #[serde(default = "default_mark_size")]
    pub size: f64,
}

fn default_mark_size() -> f64 {
    1.0
}

/// Rectangular zone for resistance/support visualization
#[derive(Debug, Deserialize, Clone)]
pub struct Zone {
    /// Left timestamp (ms) - when signal was confirmed
    pub x1: i64,
    /// Right timestamp (ms) - last candle timestamp
    pub x2: i64,
    /// Bottom price
    pub y1: f64,
    /// Top price
    pub y2: f64,
    /// Hex color with alpha "#RRGGBBAA"
    pub color: String,
}

/// Vertical line for marking specific timestamps (e.g., alert fire points)
#[derive(Debug, Deserialize, Clone)]
pub struct VLine {
    /// Timestamp in milliseconds
    pub time: i64,
    /// Hex color "#RRGGBB" or "#RRGGBBAA"
    pub color: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct HLine {
    #[serde(default)]
    pub dotted_from_ms: Option<i64>,
    pub price: f64,
    pub label: String,
    pub color: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ChartMove {
    pub from: f64,
    pub to: f64,
    pub label: String,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PathStyle {
    Step,
    Dotted,
    Projected,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PricePath {
    pub style: PathStyle,
    pub color: String,
    pub label: String,
    pub extend_right: bool,
    pub points: Vec<(i64, Option<f64>)>,
}

impl PricePath {
    fn segments(&self, first_ts: i64, right: f64) -> Vec<[(f64, f64); 2]> {
        let mut segments = Vec::new();
        let mut previous: Option<(f64, f64)> = None;
        for &(time, price) in &self.points {
            let x = time.saturating_sub(first_ts) as f64;
            let current = price
                .filter(|p| p.is_finite() && *p > 0.0)
                .map(|p| (x, p.ln()));
            if let Some((px, py)) = previous {
                if self.style == PathStyle::Step {
                    segments.push([(px, py), (x, py)]);
                    if let Some(point) = current {
                        segments.push([(x, py), point]);
                    }
                } else if let Some(point) = current {
                    segments.push([(px, py), point]);
                }
            }
            previous = current;
        }
        if self.extend_right
            && let Some(point) = previous
            && point.0 < right
        {
            segments.push([point, (right, point.1)]);
        }
        segments
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct ChartStudies {
    pub upper: Vec<Option<f64>>,
    pub middle: Vec<Option<f64>>,
    pub lower: Vec<Option<f64>>,
    pub macd_histogram: Vec<Option<f64>>,
    #[serde(default)]
    pub grouped: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Plots {
    #[serde(default)]
    pub paths: Vec<PricePath>,
    #[serde(default)]
    pub price_move: Option<ChartMove>,
    #[serde(default)]
    pub hlines: Vec<HLine>,
    #[serde(default)]
    pub marks: Vec<Mark>,
    #[serde(default)]
    pub zones: Vec<Zone>,
    #[serde(default)]
    pub vlines: Vec<VLine>,
}

/// Safely convert milliseconds timestamp to local DateTime.
/// Returns an error if the timestamp is invalid.
fn safe_timestamp_to_local(millis: i64) -> Result<DateTime<Local>, Box<dyn Error>> {
    match Utc.timestamp_millis_opt(millis) {
        LocalResult::Single(utc_dt) => Ok(utc_dt.with_timezone(&Local)),
        _ => Err(format!("Invalid timestamp: {}", millis).into()),
    }
}

/// Sanitize a path component by stripping dangerous characters
fn sanitize_path_component(s: &str) -> String {
    s.replace(['/', '\\'], "").replace("..", "")
}

fn native_price(price: f64) -> String {
    if price == 0.0 {
        return "0".into();
    }
    let mut magnitude = price.abs().log10().floor() as i32;
    if !(-16..=18).contains(&magnitude) {
        return format!("{price:.4e}");
    }
    let factor = 10_f64.powi(4 - magnitude);
    let rounded = (price * factor).round() / factor;
    magnitude = rounded.abs().log10().floor() as i32;
    let decimals = (4 - magnitude).max(0) as usize;
    let value = format!("{rounded:.decimals$}");
    let (whole, frac) = value.split_once('.').unwrap_or((&value, ""));
    let digits = whole.trim_start_matches('-');
    let mut out = if whole.starts_with('-') {
        "-".to_owned()
    } else {
        String::new()
    };
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    out
}

/// Maximum concurrent chart threads
static ACTIVE_THREADS: AtomicUsize = AtomicUsize::new(0);
const MAX_CONCURRENT_CHARTS: usize = 4;

// ─── Logger ─────────────────────────────────────────────────────────────────

fn stdout_is_journal() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
            return false;
        };
        let Ok(fd) = std::fs::metadata("/proc/self/fd/1") else {
            return false;
        };
        stream
            .to_str()
            .is_some_and(|s| s == format!("{}:{}", fd.dev(), fd.ino()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn journal_prefix(journal: bool, level: Level) -> &'static str {
    if !journal {
        return "";
    }
    match level {
        Level::Error => "<3>",
        Level::Warn => "<4>",
        Level::Info => "<6>",
        Level::Debug | Level::Trace => "<7>",
    }
}

fn setup_logger() {
    struct CorkyLogger {
        max_level: LevelFilter,
        color: bool,
        journal: bool,
    }

    impl log::Log for CorkyLogger {
        fn enabled(&self, metadata: &Metadata) -> bool {
            metadata.level() <= self.max_level
        }

        fn log(&self, record: &Record) {
            if !self.enabled(record.metadata()) {
                return;
            }

            let timestamp = Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");

            let msg = record.args().to_string();

            const RESET: &str = "\x1b[0m";
            const GRAY: &str = "\x1b[90m";
            const RED: &str = "\x1b[31m";
            const YELLOW: &str = "\x1b[33m";
            const CYAN: &str = "\x1b[36m";
            const GREEN: &str = "\x1b[32m";
            const MAGENTA: &str = "\x1b[35m";

            let (color, prefix) = match record.level() {
                Level::Error => (RED, "ERROR"),
                Level::Warn => (YELLOW, "WARN "),
                Level::Info => {
                    if msg.contains("[INIT]") || msg.contains("[READY]") {
                        (GREEN, "INIT ")
                    } else if msg.contains("Chart Request") || msg.contains("[CHART]") {
                        (CYAN, "CHART")
                    } else if msg.contains("notification") || msg.contains("telegram") {
                        (MAGENTA, "NOTIF")
                    } else {
                        (GRAY, "INFO ")
                    }
                }
                Level::Debug => (GRAY, "DEBUG"),
                Level::Trace => (GRAY, "TRACE"),
            };

            if self.color {
                println!("{color}{timestamp} [{prefix}] {msg}{RESET}");
            } else {
                println!(
                    "{}{timestamp} [{prefix}] {msg}",
                    journal_prefix(self.journal, record.level())
                );
            }
        }

        fn flush(&self) {}
    }

    let level = match std::env::var("RUST_LOG")
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "trace" => LevelFilter::Trace,
        "debug" => LevelFilter::Debug,
        "warn" => LevelFilter::Warn,
        "error" => LevelFilter::Error,
        _ => LevelFilter::Info,
    };

    let _ = log::set_boxed_logger(Box::new(CorkyLogger {
        max_level: level,
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        journal: stdout_is_journal(),
    }))
    .map(|()| log::set_max_level(level));
}

// ─── Main Logic ─────────────────────────────────────────────────────────────────

fn main() -> Result<(), Box<dyn Error>> {
    // Phase 6: Initialize structured logging
    setup_logger();

    let config_path = dirs::home_dir()
        .ok_or("Could not find home directory")?
        .join(".corky/config.toml");
    let initial_directory = get_output_directory(&config_path)?;
    info!("[INIT] Using output directory: {}", initial_directory);

    let context = zmq::Context::new();
    let socket = context.socket(zmq::DEALER)?;
    socket.set_identity(b"rustcharts")?;
    let endpoint = "tcp://127.0.0.1:6565";
    info!("[INIT] Connecting to {} as 'rustcharts'…", endpoint);
    socket.connect(endpoint)?;

    info!("[READY] Awaiting incoming chart messages…");

    // Phase 4B: Share ZMQ context for notifications
    let zmq_ctx = Arc::new(context);

    loop {
        let frames = socket.recv_multipart(0)?;
        match frames.get(1).and_then(|f| str::from_utf8(f).ok()) {
            Some(json_str) => {
                match from_str::<ChartRequest>(json_str) {
                    Ok(req) => {
                        let context = chart_log_context(&req.2);
                        // Phase 2: Concurrent thread limit
                        let current = ACTIVE_THREADS.load(Ordering::SeqCst);
                        if current >= MAX_CONCURRENT_CHARTS {
                            warn!(
                                "chart request dropped {context} active={current} max={MAX_CONCURRENT_CHARTS}"
                            );
                            continue;
                        }

                        log::debug!("chart request received {context} rows={}", req.2.data.len());
                        let mut chart_data = req.2;
                        let config_path = config_path.clone();
                        let zmq_ctx_clone = Arc::clone(&zmq_ctx);

                        ACTIVE_THREADS.fetch_add(1, Ordering::SeqCst);

                        thread::spawn(move || {
                            // Phase 2: Wrap in catch_unwind for panic protection
                            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                                handle_chart_request(&mut chart_data, &config_path, &zmq_ctx_clone)
                            }));

                            ACTIVE_THREADS.fetch_sub(1, Ordering::SeqCst);

                            match result {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => error!("chart render failed {context} error={e}"),
                                Err(_) => error!("chart render panicked {context}"),
                            }
                        });
                    }
                    Err(e) => {
                        error!(
                            "chart request rejected bytes={} line={} column={} category={:?}",
                            json_str.len(),
                            e.line(),
                            e.column(),
                            e.classify()
                        );
                    }
                }
            }
            None => {
                error!(
                    "chart request missing UTF-8 payload frames={}",
                    frames.len()
                );
            }
        }
    }
}

fn chart_log_context(data: &ChartData) -> String {
    fn bounded(value: &str) -> &str {
        value
            .char_indices()
            .nth(160)
            .map_or(value, |(i, _)| &value[..i])
    }
    format!(
        "alert_id={:?} symbol={:?} timeframe={:?}",
        bounded(data.alert_id.as_deref().unwrap_or("unassigned")),
        bounded(&data.ticker),
        bounded(&data.timeframe)
    )
}

// ─── Actual Chart Handler with Plotters ─────────────────────────────────────────

/// Find the nearest clear row in the price scale for the percentage callout.
fn move_label_y(midpoint: f64, bottom: f64, top: f64, gap: f64, occupied: &[f64]) -> f64 {
    let first = midpoint.clamp(bottom + gap, top - gap);
    let steps = ((top - bottom) / gap).ceil() as usize;
    for step in 0..=steps {
        let offset = step as f64 * gap;
        for y in [first + offset, first - offset] {
            if (bottom + gap..=top - gap).contains(&y)
                && occupied.iter().all(|other| (y - other).abs() >= gap)
            {
                return y;
            }
        }
    }
    first
}

/// Remove each unusable candle and its aligned colors and study samples together.
fn prepare_chart_rows(data: &mut ChartData) -> Result<(), Box<dyn Error>> {
    if let Some(studies) = &data.studies {
        if [
            &studies.upper,
            &studies.middle,
            &studies.lower,
            &studies.macd_histogram,
        ]
        .iter()
        .any(|series| series.len() != data.data.len())
        {
            return Err("misaligned strategy studies".into());
        }
    }
    if data.data.iter().all(|row| row.len() >= 5) {
        return Ok(());
    }
    let usable: Vec<_> = data.data.iter().map(|row| row.len() >= 5).collect();
    fn align<T>(values: &mut Vec<T>, usable: &[bool]) {
        let mut positions = usable.iter();
        values.retain(|_| positions.next().copied().unwrap_or(false));
    }
    align(&mut data.data, &usable);
    align(&mut data.candle_colors, &usable);
    if let Some(colors) = &mut data.volume_colors {
        align(colors, &usable);
    }
    if let Some(studies) = &mut data.studies {
        for values in [
            &mut studies.upper,
            &mut studies.middle,
            &mut studies.lower,
            &mut studies.macd_histogram,
        ] {
            align(values, &usable);
        }
    }
    warn!(
        "chart input has incomplete candles {} skipped={}",
        chart_log_context(data), usable.len() - data.data.len()
    );
    if data.data.is_empty() {
        return Err("No valid candle data after processing".into());
    }
    Ok(())
}

fn handle_chart_request(
    data: &mut ChartData,
    config_path: &Path,
    zmq_ctx: &zmq::Context,
) -> Result<(), Box<dyn Error>> {
    let started = std::time::Instant::now();
    let context = chart_log_context(data);
    if data.data.is_empty() {
        warn!("chart render skipped {context} reason=empty_input");
        return Ok(());
    }

    prepare_chart_rows(data)?;

    // Phase 3G: Propagate directory creation errors
    let output_dir = get_output_directory(config_path)?;
    fs::create_dir_all(&output_dir)?;

    // Phase 3F: Sanitize file path components
    let file_path = match &data.image_filename {
        Some(filename) => format!("{}/{}", output_dir, sanitize_path_component(filename)),
        None => format!(
            "{}/{}_{}.png",
            output_dir,
            sanitize_path_component(&data.ticker),
            sanitize_path_component(&data.timeframe)
        ),
    };

    // --- 1) Parse Timestamps and OHLCV; find min & max for Y ---
    let mut min_price = f64::MAX;
    let mut max_price = f64::MIN;
    let mut max_volume = 0.0;

    // Convert timestamps to Local DateTime for the range
    let candle_count = data.data.len();
    let first_ts = data.data[0][0] as i64;
    let last_ts = data.data[candle_count - 1][0] as i64;

    let start_dt: DateTime<Local> = safe_timestamp_to_local(first_ts)?;
    let end_dt: DateTime<Local> = safe_timestamp_to_local(last_ts)?;

    // We will store the data in a vector of (DateTime<Local>, open, high, low, close, volume, color_hex)
    let mut processed_data = Vec::with_capacity(candle_count);

    for (i, row) in data.data.iter().enumerate() {
        // row: [ts, open, high, low, close, volume] (assuming exactly that structure)
        let ts = row[0] as i64;
        let o = row[1].max(1e-12);
        let h = row[2].max(1e-12);
        let l = row[3].max(1e-12);
        let c = row[4].max(1e-12);
        let v = row.get(5).cloned().unwrap_or(0.0);

        let local_min = o.min(h).min(l).min(c);
        let local_max = o.max(h).max(l).max(c);
        if local_min < min_price {
            min_price = local_min;
        }
        if local_max > max_price {
            max_price = local_max;
        }
        if v > max_volume {
            max_volume = v;
        }

        let dt_local: DateTime<Local> = safe_timestamp_to_local(ts)?;

        // If for some reason we have fewer colors than candles, fallback to black
        let color_hex = data
            .candle_colors
            .get(i)
            .cloned()
            .unwrap_or_else(|| "#000000".to_string());

        processed_data.push((dt_local, o, h, l, c, v, color_hex));
    }

    // Phase 5A: Reuse min/max from first loop instead of redundant second pass
    let levels: Vec<_> = data
        .plots
        .hlines
        .iter()
        .filter(|line| line.price.is_finite() && line.price > 0.0)
        .collect();
    for level in &levels {
        min_price = min_price.min(level.price);
        max_price = max_price.max(level.price);
    }
    for price in data
        .plots
        .paths
        .iter()
        .flat_map(|p| &p.points)
        .filter_map(|(_, v)| *v)
        .filter(|p| p.is_finite() && *p > 0.0)
    {
        min_price = min_price.min(price);
        max_price = max_price.max(price);
    }
    if let Some(studies) = &data.studies {
        for &price in studies
            .lower
            .iter()
            .chain(&studies.upper)
            .flatten()
            .filter(|v| v.is_finite() && **v > 0.0)
        {
            min_price = min_price.min(price);
            max_price = max_price.max(price);
        }
    }
    if let Some(span) = &data.plots.price_move {
        for price in [span.from, span.to]
            .into_iter()
            .filter(|v| v.is_finite() && *v > 0.0)
        {
            min_price = min_price.min(price);
            max_price = max_price.max(price);
        }
    }
    let highest_price = max_price;
    let lowest_price = min_price;

    // Phase 3D: Guard ln() on zero/negative
    if highest_price <= 0.0 || lowest_price <= 0.0 {
        return Err(format!(
            "Invalid price range: highest={}, lowest={}",
            highest_price, lowest_price
        )
        .into());
    }

    let level_margin = if levels.is_empty() {
        0.0
    } else {
        ((highest_price / lowest_price).ln() * 0.055).max(0.001)
    };
    let min_log_for_chart = lowest_price.ln() - level_margin;

    // Add a bit of padding to the max price (0.2%) to ensure highest candle is visible
    let padding_factor = 1.002;
    let padded_max_price = highest_price * padding_factor;
    let max_log_for_chart = padded_max_price.ln() + level_margin;

    // Increase plot dimensions for a larger chart
    let plot_width = 1280;
    let plot_height = 960;
    let root_area = BitMapBackend::new(&file_path, (plot_width, plot_height)).into_drawing_area();
    root_area.fill(&WHITE)?;

    // Log price range in a clean format
    let format_with_commas = |price: f64| -> String {
        let price_int = price.round() as i64;
        format!("{}", price_int)
            .as_bytes()
            .rchunks(3)
            .rev()
            .map(std::str::from_utf8)
            .collect::<Result<Vec<&str>, _>>()
            .unwrap_or_else(|_| vec!["?"])
            .join(",")
    };

    debug!(
        "Price range: ${} - ${}",
        format_with_commas(lowest_price),
        format_with_commas(highest_price)
    );

    // Allocate more height for the table area and include title space
    let title_height = 40; // Dedicated space for the title
    let table_height = 100; // More height for the table
    let header_height = title_height + table_height;

    // Split the drawing area into three parts: title, table, and chart
    let (header_area, body_area) = root_area.split_vertically(header_height);
    let pane_height = if data.studies.is_some() { 188 } else { 0 };
    let (chart_area, hist_area) =
        body_area.split_vertically(body_area.dim_in_pixel().1 as i32 - pane_height);
    let (title_area, table_area) = header_area.split_vertically(title_height);

    // Apply horizontal margin to the table area (inset from left and right)
    let margin_percent = 0.15; // 15% margin on each side
    let left_margin = (plot_width as f64 * margin_percent) as u32;
    let right_margin = plot_width - (plot_width as f64 * margin_percent) as u32;
    // Split into left margin, table area, and right margin
    let (_left_area, rest) = table_area.split_horizontally(left_margin);
    let (table_area, _right_area) = rest.split_horizontally(right_margin - left_margin);

    let effective_chart_area_width = plot_width as f64 * 0.85;
    let num_candles = processed_data.len();

    let pixel_gap_between_candles = 1.0;
    let candles_to_fit = num_candles as f64;

    let total_gap_space = pixel_gap_between_candles * (candles_to_fit - 1.0);
    let _available_width = effective_chart_area_width - total_gap_space;

    // Tighter right edge in time
    let last_candle_time = processed_data
        .last()
        .map(|(dt, _, _, _, _, _, _)| *dt)
        .unwrap_or(end_dt);
    let tight_end_dt = last_candle_time + chrono::Duration::seconds(1);
    // Instead of calculating the exact milliseconds per pixel (which can cause overflow),
    // we'll use a safer approach with relative positioning
    let total_time_span_millis = tight_end_dt.timestamp_millis() - start_dt.timestamp_millis();

    // Safety check to avoid potential overflow
    if total_time_span_millis <= 0 || total_time_span_millis > i64::MAX / 2 {
        warn!("Time span is too large or invalid, adjusting calculations");
    }

    let volume_visible_bottom = min_log_for_chart;
    let volume_visible_top = min_log_for_chart + (0.15 * (max_log_for_chart - min_log_for_chart));

    let log_to_price = |log_val: f64| -> f64 { log_val.exp() };
    let volume_to_log_scale = |vol: f64| -> f64 {
        if max_volume <= 0.0 {
            return volume_visible_bottom;
        }
        let normalized_vol = vol / max_volume;
        volume_visible_bottom + (normalized_vol * (volume_visible_top - volume_visible_bottom))
    };

    let millis_since_start =
        |dt: DateTime<Local>| -> i64 { dt.timestamp_millis() - start_dt.timestamp_millis() };

    // Calculate millisecond values for start and end points
    let start_millis = 0; // 0 milliseconds since start
    let end_millis = millis_since_start(end_dt);

    // Calculate the duration of one candle in milliseconds
    let total_candles = processed_data.len() as f64;
    let candle_duration_ms = (end_millis - start_millis) as f64 / total_candles;

    let right_margin_bars = if levels.is_empty() {
        3.0
    } else {
        (total_candles * 0.25).max(14.0)
    };
    let padded_end_millis = end_millis as f64 + candle_duration_ms * right_margin_bars;

    debug!(
        "  - Time range converted to milliseconds: {} to {} ms (with padding: {} ms)",
        start_millis, end_millis, padded_end_millis
    );

    // Build the chart using milliseconds since start instead of DateTime objects or hours
    let mut chart_context = ChartBuilder::on(&chart_area)
        .margin(10)
        .margin_bottom(20)
        .set_label_area_size(LabelAreaPosition::Left, 0)
        .set_label_area_size(LabelAreaPosition::Right, 80)
        .set_label_area_size(
            LabelAreaPosition::Bottom,
            if data.studies.is_some() { 4 } else { 40 },
        )
        .build_cartesian_2d(
            (start_millis as f64)..padded_end_millis,
            min_log_for_chart..max_log_for_chart,
        )?;

    // Title is centered in its own dedicated area at the very top of the canvas
    let title_style = TextStyle::from(("sans-serif", 24)).color(&BLACK);

    // Calculate the exact center of the entire canvas width (not just title area)
    let _title_pos = ((plot_width / 2) as i32, title_height / 2);

    // Draw a white background for the title area
    title_area.fill(&WHITE)?;

    // Draw the title text
    let text_width = data.title.len() as i32 * 15;
    let y_axis_width = 80;

    let centered_x = (plot_width as i32 / 2) - (text_width / 2) + (y_axis_width / 2);

    title_area.draw_text(&data.title, &title_style, (centered_x, title_height / 2))?;

    // Clear the table area with white before we begin
    table_area.fill(&WHITE)?;

    // Create a formatter to convert milliseconds back to readable dates
    let millis_to_datetime = |millis: &f64| -> String {
        let dt = start_dt + chrono::Duration::milliseconds(*millis as i64);
        if data.native_quote_prices {
            dt.with_timezone(&Utc).format("%m-%d %H:%M").to_string()
        } else {
            dt.format("%m-%d %H:%M").to_string()
        }
    };

    // Phase 5D: Pre-compute candle/wick widths before draw loops
    let total_millis_span = (end_millis as f64) - (start_millis as f64);
    let candle_width = total_millis_span / processed_data.len() as f64 * 0.8;
    let wick_width = candle_width * 0.15;

    chart_context
        .configure_mesh()
        .light_line_style(RGBColor(235, 235, 235))
        .axis_style(RGBColor(150, 150, 150))
        .x_labels(if data.studies.is_some() { 0 } else { 16 })
        .x_desc(if data.native_quote_prices && data.studies.is_none() {
            "UTC"
        } else {
            ""
        })
        .x_label_formatter(&millis_to_datetime)
        .y_labels(8)
        .disable_mesh()
        .x_label_style(TextStyle::from(("sans-serif", 12)))
        .y_label_style(("sans-serif", 15))
        .y_desc("Price")
        .y_label_formatter(&|y| {
            let actual_price = log_to_price(*y);
            if data.native_quote_prices {
                return native_price(actual_price);
            }
            let rounded_price = if actual_price >= 100000.0 {
                (actual_price / 500.0).round() * 500.0
            } else if actual_price >= 10000.0 {
                (actual_price / 100.0).round() * 100.0
            } else if actual_price >= 1000.0 {
                (actual_price / 50.0).round() * 50.0
            } else {
                (actual_price / 10.0).round() * 10.0
            };
            let price_int = rounded_price as i64;
            let formatted = format!("{}", price_int)
                .as_bytes()
                .rchunks(3)
                .rev()
                .map(std::str::from_utf8)
                .collect::<Result<Vec<&str>, _>>()
                .unwrap_or_else(|_| vec!["?"])
                .join(",");
            format!("${}", formatted)
        })
        .y_desc("Price")
        .draw()?;

    // Add some horizontal grid lines
    let y_step = (max_log_for_chart - min_log_for_chart) / 8.0;
    for i in 0..17 {
        let y_pos = min_log_for_chart + (y_step * (i as f64 / 2.0));
        let line_style = if i % 2 == 0 {
            RGBColor(235, 235, 235).stroke_width(1)
        } else {
            RGBColor(240, 240, 240).stroke_width(1)
        };
        chart_context.draw_series(std::iter::once(PathElement::new(
            vec![(start_millis as f64, y_pos), (end_millis as f64, y_pos)],
            line_style,
        )))?;
    }

    // Add a few vertical grid lines (using hours-based coordinates)
    let x_range = (end_millis as f64) - (start_millis as f64);
    let x_step = x_range / 5.0;
    for i in 0..6 {
        let x_pos = (start_millis as f64) + (x_step * i as f64);
        chart_context.draw_series(std::iter::once(PathElement::new(
            vec![(x_pos, min_log_for_chart), (x_pos, max_log_for_chart)],
            RGBColor(245, 245, 245).stroke_width(1),
        )))?;
    }

    // --- Draw zones (semi-transparent rectangles behind everything) ---
    for zone in &data.plots.zones {
        let x1 = (zone.x1 - start_dt.timestamp_millis()) as f64;
        let x2 = (zone.x2 - start_dt.timestamp_millis()) as f64;

        let y1_log = zone.y1.max(1e-12).ln();
        let y2_log = zone.y2.max(1e-12).ln();

        let color = parse_hex_color_with_alpha(&zone.color);

        // Phase 4A: Log zone draw failures
        if let Err(e) = chart_context.draw_series(std::iter::once(Rectangle::new(
            [(x1, y1_log), (x2, y2_log)],
            color.filled(),
        ))) {
            warn!("Failed to draw zone: {}", e);
        }
    }

    // --- Draw vertical lines (e.g., alert fire timestamps) ---
    for vline in &data.plots.vlines {
        let x = (vline.time - start_dt.timestamp_millis()) as f64;
        let color = parse_hex_color_with_alpha(&vline.color);
        // Phase 4A: Log vline draw failures
        if let Err(e) = chart_context.draw_series(std::iter::once(PathElement::new(
            vec![(x, min_log_for_chart), (x, max_log_for_chart)],
            color.stroke_width(2),
        ))) {
            warn!("Failed to draw vline: {}", e);
        }
    }

    // --- Volume bars (draw behind candles) ---
    chart_context.draw_series(processed_data.iter().enumerate().map(
        |(idx, (dt, _o, _h, _l, _c, v, _color_hex))| {
            let dt_hours = millis_since_start(*dt) as f64;
            // Phase 5D: Use pre-computed candle_width
            let x0 = dt_hours - (candle_width / 2.0);
            let x1 = dt_hours + (candle_width / 2.0);

            let y_bottom = volume_visible_bottom;
            let y_top = volume_to_log_scale(*v);

            let volume_color = data
                .volume_colors
                .as_ref()
                .and_then(|colors| colors.get(idx).cloned())
                .map(|color| parse_hex_color(&color))
                .unwrap_or_else(|| RGBColor(130, 130, 130));

            Rectangle::new(
                [(x0, y_bottom), (x1, y_top)],
                if data.volume_spike_candles {
                    volume_color.filled()
                } else {
                    volume_color.mix(0.8).filled()
                },
            )
        },
    ))?;

    // Sort data by timestamp to ensure correct order for candle drawing
    processed_data.sort_by(|a, b| a.0.cmp(&b.0));

    // --- Draw the dotted line for current price on the last candle ---
    let last_candle = processed_data.last().cloned();
    // Phase 3D: Use 1e-12 instead of 0.0 fallback for current_price to protect ln()
    let current_price = last_candle
        .as_ref()
        .map(|(_, _, _, _, c, _, _)| *c)
        .unwrap_or(1e-12);
    let current_price_log = current_price.ln();

    let (_is_green, last_candle_color) = if let Some((_, o, _, _, c, _, _)) = last_candle {
        let is_up = c >= o;
        if is_up {
            (true, RGBColor(0, 150, 0))
        } else {
            (false, RGBColor(180, 0, 0))
        }
    } else {
        (true, RGBColor(0, 150, 0))
    };

    let display_price = |price| {
        if data.native_quote_prices {
            native_price(price)
        } else {
            format!("${}", format_with_commas(price))
        }
    };

    // Draw a single horizontal line at the current price level for reference
    chart_context.draw_series(std::iter::once(PathElement::new(
        vec![
            (start_millis as f64, current_price_log),
            (end_millis as f64, current_price_log),
        ],
        RGBColor(100, 100, 100).stroke_width(1),
    )))?;

    // Now draw the table in table_area instead of showing the price on the chart
    // Find the highest price in the visible plot
    let highest_price = processed_data
        .iter()
        .map(|(_, _, h, _, _, _, _)| *h)
        .fold(f64::NEG_INFINITY, f64::max);

    // Calculate percentage from high
    let percent_from_high = if highest_price > 0.0 {
        ((highest_price - current_price) / highest_price) * 100.0
    } else {
        0.0
    };

    // Table setup
    let mut rows = [
        if data.native_quote_prices {
            "Signal bar close"
        } else {
            "Current Price"
        },
        "High (in plot)",
        "% from High",
    ];
    let mut table_data = [
        display_price(current_price),
        display_price(highest_price),
        if data.native_quote_prices {
            format!("{}%", native_price(percent_from_high))
        } else {
            format!("{percent_from_high:.2}%")
        },
    ];
    if let Some(summary) = &data.position_summary {
        for (i, (label, value)) in summary.iter().enumerate() {
            rows[i] = label.as_str();
            table_data[i].clone_from(value);
        }
    }

    // Compute cell sizes
    let cell_h = table_height as f64 / (rows.len() + 1) as f64;

    // First, fill the table area with white for a clean background
    table_area.fill(&WHITE)?;

    // Setup for cell drawing
    let cell_padding = 5;
    let section_width = table_area.get_pixel_range().0.end - table_area.get_pixel_range().0.start;
    let mid_point = section_width / 2;

    // Calculate optimal row height with spacing
    let row_spacing = (cell_h * 0.15) as i32;
    let effective_row_height = cell_h as i32 - row_spacing;

    // Cell background color - medium grey for good visibility
    let cell_bg_color = RGBColor(220, 220, 220);

    // Additional padding for bottom of cells
    let bottom_padding = 6;

    for (ri, row_label) in rows.iter().enumerate() {
        // Calculate position with proper spacing between rows
        let row_pos =
            (ri as i32 * (effective_row_height + row_spacing + bottom_padding)) + cell_padding;
        let row_height = effective_row_height;
        let row_center = row_pos + (row_height / 2);

        // Text color based on data
        let text_color = if ri == 0 { &last_candle_color } else { &BLACK };

        // Draw left column cell with padding on all sides
        table_area.draw(&Rectangle::new(
            [
                (cell_padding, row_pos),
                (mid_point - cell_padding, row_pos + row_height),
            ],
            cell_bg_color.filled(),
        ))?;

        // Draw right column cell with padding on all sides
        table_area.draw(&Rectangle::new(
            [
                (mid_point + cell_padding, row_pos),
                (section_width - cell_padding, row_pos + row_height),
            ],
            cell_bg_color.filled(),
        ))?;

        let text_y_adjustment = 4;
        let text_y_pos = row_center - text_y_adjustment;

        // Left column text (label) with proper vertical alignment
        table_area.draw(&Text::new(
            row_label.to_string(),
            (cell_padding * 4, text_y_pos),
            ("sans-serif", 14).into_font().color(text_color),
        ))?;

        // Right column text (value) with proper vertical alignment
        table_area.draw(&Text::new(
            table_data[ri].clone(),
            (mid_point + cell_padding * 4, text_y_pos),
            ("sans-serif", 14).into_font().color(text_color),
        ))?;
    }

    // Add a horizontal line at the current price level using the same color as the last candle
    chart_context.draw_series(std::iter::once(PathElement::new(
        vec![
            (start_millis as f64, current_price_log),
            (end_millis as f64, current_price_log),
        ],
        last_candle_color.stroke_width(1),
    )))?;

    if let Some(studies) = &data.studies {
        for (values, ink) in [
            (&studies.upper, RGBColor(100, 135, 178)),
            (&studies.middle, RGBColor(151, 168, 190)),
            (&studies.lower, RGBColor(100, 135, 178)),
        ] {
            for j in 1..values.len() {
                if let (Some(a), Some(b)) = (values[j - 1], values[j])
                    && a > 0.0
                    && b > 0.0
                {
                    chart_context.draw_series(std::iter::once(PathElement::new(
                        vec![
                            (
                                data.data[j - 1][0] - start_dt.timestamp_millis() as f64,
                                a.ln(),
                            ),
                            (data.data[j][0] - start_dt.timestamp_millis() as f64, b.ln()),
                        ],
                        ink.stroke_width(1),
                    )))?;
                }
            }
        }
        let title = price_study_label(data.volume_spike_candles, studies.grouped);
        chart_area.draw(&Text::new(
            title,
            (15, 16),
            ("sans-serif", 14).into_font().color(&RGBColor(57, 78, 101)),
        ))?;
    }
    // --- Draw the candlestick bodies (no wicks) with consistent spacing ---

    // First draw the wicks (thin dark grey rectangles) so they appear behind the candle bodies
    chart_context.draw_series(
        processed_data
            .iter()
            .map(|(dt, _o, h, l, _c, _v, color_hex)| {
                let dt_millis = millis_since_start(*dt) as f64;

                // Phase 5D: Use pre-computed wick_width
                let wick_left = dt_millis - (wick_width / 2.0);
                let wick_right = dt_millis + (wick_width / 2.0);

                let high_log = h.ln();
                let low_log = l.ln();

                Rectangle::new(
                    [(wick_left, high_log), (wick_right, low_log)],
                    candle_wick_color(data.volume_spike_candles, color_hex).filled(),
                )
            }),
    )?;

    // Next draw the candle bodies on top of the wicks
    chart_context.draw_series(
        processed_data
            .iter()
            .map(|(dt, o, _h, _l, c, _v, color_hex)| {
                let open_log = o.ln();
                let close_log = c.ln();

                let txt = color_hex.trim_start_matches('#');
                let rgb = u32::from_str_radix(txt, 16).unwrap_or(0);
                let r = ((rgb >> 16) & 0xFF) as u8;
                let g = ((rgb >> 8) & 0xFF) as u8;
                let b = (rgb & 0xFF) as u8;
                let candle_color = RGBColor(r, g, b);

                let (body_top, body_bottom) = if open_log <= close_log {
                    (close_log, open_log)
                } else {
                    (open_log, close_log)
                };

                // Phase 5D: Use pre-computed candle_width
                let dt_millis = millis_since_start(*dt) as f64;
                let body_left = dt_millis - (candle_width / 2.0);
                let body_right = dt_millis + (candle_width / 2.0);

                Rectangle::new(
                    [(body_left, body_top), (body_right, body_bottom)],
                    candle_color.filled(),
                )
            }),
    )?;

    // --- Draw markers from plots.marks ---
    let candle_duration_millis = if processed_data.len() > 1 {
        let total_millis = (end_millis as f64) - (start_millis as f64);
        total_millis / processed_data.len() as f64
    } else {
        60000.0 // Default 1 minute if only one candle
    };
    let marker_candle_width = candle_duration_millis * 0.8;

    // Phase 5C: Pre-build sorted timestamp vec for binary search
    let candle_timestamps: Vec<i64> = processed_data
        .iter()
        .map(|(dt, _, _, _, _, _, _)| millis_since_start(*dt))
        .collect();

    for path in &data.plots.paths {
        let color = parse_hex_color(&path.color);
        let segments = path.segments(first_ts, padded_end_millis);
        if path.style == PathStyle::Step {
            chart_context.draw_series(
                segments
                    .into_iter()
                    .map(|p| PathElement::new(p, color.stroke_width(2))),
            )?;
        } else {
            let dash = if path.style == PathStyle::Projected {
                8
            } else {
                3
            };
            chart_context.draw_series(segments.into_iter().map(|p| {
                plotters::element::DashedPathElement::new(p, dash, 4, color.stroke_width(2))
            }))?;
            if path.style == PathStyle::Dotted {
                chart_context.draw_series(path.points.iter().filter_map(|(t, p)| {
                    let y = p.filter(|p| p.is_finite() && *p > 0.0)?.ln();
                    Some(Circle::new(
                        (t.saturating_sub(first_ts) as f64, y),
                        3,
                        color.filled(),
                    ))
                }))?;
            }
        }
    }
    for mark in &data.plots.marks {
        let mark_time_millis = mark.time - start_dt.timestamp_millis();
        let x = mark_time_millis as f64;

        // Phase 5C: Binary search for candle lookup O(log N) instead of O(N)
        let half_candle = (candle_duration_millis as i64) / 2;
        let candle_idx = {
            let pos = candle_timestamps.partition_point(|&t| t < mark_time_millis);
            // Check the candidate and its neighbor for closest match
            let mut found = None;
            if pos < candle_timestamps.len()
                && (candle_timestamps[pos] - mark_time_millis).abs() < half_candle
            {
                found = Some(pos);
            } else if pos > 0 && (candle_timestamps[pos - 1] - mark_time_millis).abs() < half_candle
            {
                found = Some(pos - 1);
            }
            found
        };

        if let Some(idx) = candle_idx {
            let (_, _, h, l, _, _, _) = &processed_data[idx];
            let size = mark.size;
            let log_range = max_log_for_chart - min_log_for_chart;
            let offset = log_range * 0.02 * size;

            let y = if mark.position == "above" {
                h.ln() + offset
            } else {
                l.ln() - offset
            };

            let color = parse_hex_color(&mark.color);
            if mark.shape.as_deref() == Some("circle") {
                chart_context.draw_series(std::iter::once(Circle::new(
                    (x, y),
                    5,
                    color.stroke_width(2),
                )))?;
                continue;
            }
            let triangle_half_width = marker_candle_width / 3.0 * size;
            let triangle_height = offset / 2.0;

            // Draw triangle marker
            if mark.position == "above" {
                chart_context.draw_series(std::iter::once(Polygon::new(
                    vec![
                        (x, y - triangle_height),
                        (x - triangle_half_width, y + triangle_height),
                        (x + triangle_half_width, y + triangle_height),
                    ],
                    color.filled(),
                )))?;
            } else {
                chart_context.draw_series(std::iter::once(Polygon::new(
                    vec![
                        (x, y + triangle_height),
                        (x - triangle_half_width, y - triangle_height),
                        (x + triangle_half_width, y - triangle_height),
                    ],
                    color.filled(),
                )))?;
            }

            // Draw label text if provided
            if let Some(text) = &mark.text {
                let text_y = if mark.position == "above" {
                    y + offset * 1.2
                } else {
                    y - offset * 1.2
                };
                let font_size = (12.0 * size).max(8.0) as i32;
                chart_context.draw_series(std::iter::once(Text::new(
                    text.clone(),
                    (x, text_y),
                    TextStyle::from(("sans-serif", font_size))
                        .color(&color)
                        .pos(plotters::style::text_anchor::Pos::new(
                            if idx >= processed_data.len() * 3 / 4 {
                                plotters::style::text_anchor::HPos::Right
                            } else {
                                plotters::style::text_anchor::HPos::Left
                            },
                            plotters::style::text_anchor::VPos::Top,
                        )),
                )))?;
            }
        }
    }

    // Price levels extend through the candles and into a clear right margin.
    let mut label_levels: Vec<f64> = Vec::new();
    let label_gap = (max_log_for_chart - min_log_for_chart) * 0.037;
    let mut level_labels = Vec::new();
    for level in &levels {
        let color = parse_hex_color(&level.color);
        let y = level.price.ln();
        let start = start_millis as f64;
        let split = level.dotted_from_ms.map_or(padded_end_millis, |time| {
            (time.saturating_sub(first_ts) as f64).clamp(start, padded_end_millis)
        });
        if split > start {
            chart_context.draw_series(std::iter::once(PathElement::new(
                [(start, y), (split, y)],
                color.stroke_width(2),
            )))?;
        }
        if split < padded_end_millis {
            chart_context.draw_series(std::iter::once(
                plotters::element::DashedPathElement::new(
                    [(split, y), (padded_end_millis, y)],
                    2,
                    5,
                    color.stroke_width(2),
                ),
            ))?;
        }
        level_labels.push((level.label.as_str(), level.price, color));
    }
    for path in &data.plots.paths {
        if path.extend_right
            && !path.label.is_empty()
            && let Some((_, Some(price))) = path.points.last()
        {
            level_labels.push((path.label.as_str(), *price, parse_hex_color(&path.color)));
        }
    }
    let (width, height) = chart_context.plotting_area().dim_in_pixel();
    let y_pixel = (max_log_for_chart - min_log_for_chart) / f64::from(height.max(1));
    let x_pixel = (padded_end_millis - start_millis as f64) / f64::from(width.max(1));
    let margin_width = padded_end_millis - end_millis as f64;
    let label_x = end_millis as f64 + margin_width * 0.095;
    level_labels.sort_by(|a, b| b.1.total_cmp(&a.1));
    let price_levels: Vec<_> = level_labels
        .iter()
        .map(|(_, price, _)| price.ln())
        .collect();
    for (name, price, color) in level_labels {
        use plotters::style::text_anchor::{HPos, Pos, VPos};
        let y = price.ln();
        let wanted = y + 9.0 * y_pixel;
        let label_y = label_levels
            .last()
            .map_or(wanted, |prior| wanted.min(prior - 16.0 * y_pixel));
        label_levels.push(label_y);
        let label = format!("{} {}", name, display_price(price));
        let font = ("sans-serif", 14).into_font().style(FontStyle::Bold);
        let style = font.color(&color).pos(Pos::new(HPos::Left, VPos::Center));
        let (w, h) = chart_area.estimate_text_size(&label, &style)?;
        chart_context.draw_series(std::iter::once(PathElement::new(
            [
                (end_millis as f64 + margin_width * 0.025, y),
                (label_x - 2.0 * x_pixel, label_y),
            ],
            color.stroke_width(1),
        )))?;
        chart_context.draw_series(std::iter::once(Rectangle::new(
            [
                (
                    label_x - x_pixel,
                    label_y - (f64::from(h) / 2.0 + 1.0) * y_pixel,
                ),
                (
                    label_x + (f64::from(w) + 2.0) * x_pixel,
                    label_y + (f64::from(h) / 2.0 + 1.0) * y_pixel,
                ),
            ],
            WHITE.filled(),
        )))?;
        chart_context.draw_series(std::iter::once(Text::new(label, (label_x, label_y), style)))?;
    }

    if let Some(span) = &data.plots.price_move
        && span.from > 0.0
        && span.to > 0.0
    {
        use plotters::style::text_anchor::{HPos, Pos, VPos};
        let ink = RGBColor(54, 73, 108);
        let y0 = span.from.ln();
        let y1 = span.to.ln();
        let space = padded_end_millis - end_millis as f64;
        let x = end_millis as f64 + space * 0.88;
        let cap = space * 0.028;
        let tip = ((max_log_for_chart - min_log_for_chart) * 0.015).min((y1 - y0).abs() * 0.30)
            * (y1 - y0).signum();
        if span.label.starts_with("Signal move") || span.label.starts_with("Fill move") {
            chart_context.draw_series(std::iter::once(
                plotters::element::DashedPathElement::new(
                    [(end_millis as f64, y1), (x, y1)],
                    5,
                    4,
                    ink.mix(0.7).stroke_width(1),
                ),
            ))?;
        }
        chart_context.draw_series([
            PathElement::new(vec![(x, y0), (x, y1)], ink.stroke_width(2)),
            PathElement::new(vec![(x - cap, y0), (x + cap, y0)], ink.stroke_width(2)),
            PathElement::new(
                vec![(x - cap, y1 - tip), (x, y1), (x + cap, y1 - tip)],
                ink.stroke_width(2),
            ),
        ])?;
        let midpoint = f64::midpoint(y0, y1);
        let mut occupied = label_levels;
        occupied.extend(price_levels);
        occupied.extend([y0, y1]);
        let plot_height = f64::from(chart_context.plotting_area().dim_in_pixel().1.max(1));
        let text_clearance = 16.0 * (max_log_for_chart - min_log_for_chart) / plot_height;
        let label_y = move_label_y(
            midpoint,
            min_log_for_chart,
            max_log_for_chart,
            text_clearance,
            &occupied,
        );
        if (label_y - midpoint).abs() > label_gap * 0.1 {
            // Keep both price endpoints exact, even when they fall on the same pixel.
            chart_context.draw_series(std::iter::once(PathElement::new(
                vec![(x, midpoint), (x + cap * 1.6, label_y), (x - cap, label_y)],
                ink.mix(0.75).stroke_width(1),
            )))?;
        }
        chart_context.draw_series(std::iter::once(Text::new(
            span.label.clone(),
            (x - cap * 1.3, label_y),
            TextStyle::from(("sans-serif", 15).into_font().style(FontStyle::Bold))
                .color(&ink)
                .pos(Pos::new(HPos::Right, VPos::Center)),
        )))?;
    }
    if let Some(studies) = &data.studies {
        let amplitude = studies
            .macd_histogram
            .iter()
            .flatten()
            .map(|x| x.abs())
            .fold(0.0_f64, f64::max)
            .max(1e-12)
            * 1.12;
        let mut pane = ChartBuilder::on(&hist_area)
            .margin(10)
            .margin_bottom(18)
            .set_label_area_size(LabelAreaPosition::Right, 80)
            .set_label_area_size(LabelAreaPosition::Bottom, 34)
            .build_cartesian_2d(
                start_millis as f64..padded_end_millis,
                -amplitude..amplitude,
            )?;
        pane.configure_mesh()
            .disable_mesh()
            .y_labels(3)
            .x_labels(9)
            .light_line_style(RGBColor(235, 235, 235))
            .x_label_formatter(&millis_to_datetime)
            .x_desc("UTC")
            .x_label_style(("sans-serif", 12))
            .y_label_style(("sans-serif", 11))
            .draw()?;
        pane.draw_series(std::iter::once(PathElement::new(
            vec![(start_millis as f64, 0.0), (padded_end_millis, 0.0)],
            RGBColor(145, 150, 155),
        )))?;
        for (i, value) in studies.macd_histogram.iter().enumerate() {
            if let Some(y) = value {
                let x = data.data[i][0] - start_dt.timestamp_millis() as f64;
                let ink = if *y >= 0.0 {
                    RGBColor(45, 151, 121)
                } else {
                    RGBColor(197, 86, 94)
                };
                pane.draw_series(std::iter::once(Rectangle::new(
                    [(x - candle_width / 2.0, 0.0), (x + candle_width / 2.0, *y)],
                    ink.filled(),
                )))?;
            }
        }
        hist_area.draw(&Text::new(
            "MACD histogram (12, 26, 9)",
            (15, 13),
            ("sans-serif", 14).into_font().color(&RGBColor(57, 78, 101)),
        ))?;
    }
    // Present and save the result
    root_area.present()?;

    info!("chart render complete {context} rows={candle_count} first_ms={first_ts} last_ms={last_ts} elapsed_ms={}", started.elapsed().as_millis());

    if data.render_only {
        return Ok(());
    }
    match send_telegram_notification(zmq_ctx, data, &file_path) {
        Ok(()) => info!("chart notification submitted to local broker {context}"),
        Err(error) => error!("chart notification submission failed {context} error={error}"),
    }

    Ok(())
}

/// Send a notification to the telegram service via ZMQ with the chart details and image path
/// Phase 4B: Accepts shared zmq::Context instead of creating a new one each call
fn send_telegram_notification(
    zmq_ctx: &zmq::Context,
    data: &ChartData,
    image_path: &str,
) -> Result<(), Box<dyn Error>> {
    let socket = zmq_ctx.socket(zmq::DEALER)?;

    // Connect to the same endpoint as the main application
    let endpoint = "tcp://127.0.0.1:6565";
    socket.connect(endpoint)?;

    // Build inner message; album fields are added conditionally so legacy
    // payload shape is preserved when not in an album.
    let mut msg = serde_json::json!({
        "text": data.desc,
        "image_path": image_path,
        "chat_id": data.chat_id,
        "subscriber_list": data.subscriber_list,
    });
    if let Some(ref gid) = data.media_group_id {
        msg["media_group_id"] = serde_json::Value::String(gid.clone());
    }
    if let Some(gs) = data.media_group_size {
        msg["media_group_size"] = serde_json::Value::Number(serde_json::Number::from(gs));
    }
    if let Some(gi) = data.media_group_index {
        msg["media_group_index"] = serde_json::Value::Number(serde_json::Number::from(gi));
    }

    let payload = serde_json::json!(["ok", "send_message", msg]);

    // Convert to string
    let json_message = payload.to_string();

    // Send the multipart message
    socket.send_multipart([b"telegram", json_message.as_bytes()], 0)?;

    Ok(())
}

#[cfg(test)]
mod native_price_tests {
    #[test]
    fn labels_quote_prices_without_currency_or_integer_rounding() {
        for (price, expected) in [
            (0.000023451, "0.000023451"),
            (0.98321, "0.98321"),
            (70299.0, "70,299"),
            (68501.2335, "68,501"),
            (1000000.1, "1,000,000"),
            (1200.5, "1,200.5"),
            (0.0, "0"),
        ] {
            assert_eq!(super::native_price(price), expected);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stop_steps_are_effective_from_their_timestamp_and_end_when_cleared() {
        let path = super::PricePath {
            style: super::PathStyle::Step,
            color: String::new(),
            label: String::new(),
            extend_right: true,
            points: vec![
                (100, Some(90.0)),
                (102, Some(95.0)),
                (105, None),
                (108, Some(88.0)),
            ],
        };
        let steps = path.segments(100, 15.0);
        assert_eq!(
            steps,
            vec![
                [(0., 90_f64.ln()), (2., 90_f64.ln())],
                [(2., 90_f64.ln()), (2., 95_f64.ln())],
                [(2., 95_f64.ln()), (5., 95_f64.ln())],
                [(8., 88_f64.ln()), (15., 88_f64.ln())]
            ]
        );
    }
    #[test]
    fn move_callout_clears_entry_and_stop_levels_even_at_break_even() {
        let occupied = [5.0, 5.005, 5.18, 5.6];
        for midpoint in [5.0, 5.0025] {
            let label = super::move_label_y(midpoint, 3.0, 9.0, 0.2, &occupied);
            assert!(occupied.iter().all(|y| (label - y).abs() >= 0.18));
        }
        assert_eq!(super::move_label_y(6.5, 3.0, 9.0, 0.2, &occupied), 6.5);
    }

    use super::*;

    fn minimal_chart_data_json(extra_fields: &str) -> String {
        // Smallest valid ChartData JSON with empty plots/data; extra_fields is
        // a comma-prefixed snippet to append before the closing brace.
        format!(
            r#"{{
                "title": "T",
                "ticker": "X",
                "timeframe": "1D",
                "cols": ["timestamp","open","high","low","close","volume"],
                "data": [],
                "candle_colors": [],
                "plots": {{"marks": [], "zones": [], "vlines": []}},
                "desc": "d"{extra}
            }}"#,
            extra = extra_fields
        )
    }

    #[test]
    fn render_context_matches_gateway_id_across_phases_without_captions_or_control_characters() {
        let mut data: ChartData = serde_json::from_str(&minimal_chart_data_json("")).unwrap();
        assert!(chart_log_context(&data).contains("unassigned"));
        data.alert_id = Some("brby|BITFINEX|tBTCUSD|1h|123".into());
        data.ticker = "line1\nline2".into();
        data.title = "private-title".into();
        data.desc = "private-caption".into();
        let line = chart_log_context(&data);
        assert!(line.contains("brby|BITFINEX|tBTCUSD|1h|123") && line.contains("line1\\nline2"));
        assert!(!line.contains('\n') && !line.contains("private-"));
        data.alert_id = Some("💛".repeat(1_000));
        assert!(chart_log_context(&data).len() < 800);
    }

    #[test]
    fn spike_candles_use_volume_colors_for_wicks_and_the_matching_study_legend() {
        for (hex, ink) in [
            ("#999999", RGBColor(153, 153, 153)),
            ("#18874b", RGBColor(24, 135, 75)),
            ("#c83b45", RGBColor(200, 59, 69)),
        ] {
            assert_eq!(candle_wick_color(true, hex), ink);
            assert_eq!(candle_wick_color(false, hex), RGBColor(70, 70, 70));
        }
        assert_eq!(price_study_label(true, false), "Volume spikes · BB (20, 2)");
        assert_eq!(price_study_label(false, false), "SCMR · BB (20, 2)");
    }

    #[test]
    fn partial_rows_cannot_shift_the_colours_bands_or_macd_of_the_rendered_signal() {
        assert_chart_survives_partial_rows(&[(1, &[1_790_000_150_000.])]);
    }

    #[test]
    fn missing_edge_candles_cannot_remove_the_remaining_signal_chart() {
        assert_chart_survives_partial_rows(&[(3, &[]), (0, &[])]);
    }

    fn assert_chart_survives_partial_rows(incomplete: &[(usize, &[f64])]) {
        let scratch = tempfile::tempdir().unwrap();
        let config = scratch.path().join("config.toml");
        fs::write(
            &config,
            format!("[charts]\ndirectory = '{}'\n", scratch.path().display()),
        )
        .unwrap();
        let context = zmq::Context::new();
        let mut clean: ChartData = serde_json::from_str(&minimal_chart_data_json("")).unwrap();
        clean.render_only = true;
        clean.volume_spike_candles = true;
        clean.image_filename = Some("clean.png".into());
        clean.data = vec![
            vec![1_790_000_000_000., 0.030, 0.034, 0.029, 0.033, 20.],
            vec![1_790_000_300_000., 0.033, 0.035, 0.031, 0.032, 3.],
            vec![1_790_000_600_000., 0.032, 0.033, 0.028, 0.029, 30.],
        ];
        clean.candle_colors = ["#18874b", "#999999", "#c83b45"]
            .map(str::to_owned)
            .to_vec();
        clean.volume_colors = Some(clean.candle_colors.clone());
        clean.studies = Some(ChartStudies {
            upper: vec![Some(0.034), Some(0.035), Some(0.036)],
            middle: vec![Some(0.032), Some(0.033), Some(0.034)],
            lower: vec![Some(0.030), Some(0.031), Some(0.032)],
            macd_histogram: vec![Some(0.001), Some(0.), Some(-0.002)],
            grouped: false,
        });
        handle_chart_request(&mut clean, &config, &context).unwrap();
        let mut partial = clean.clone();
        partial.image_filename = Some("partial.png".into());
        for &(index, row) in incomplete {
            partial.data.insert(index, row.to_vec());
            partial.candle_colors.insert(index, "#000000".into());
            partial
                .volume_colors
                .as_mut()
                .unwrap()
                .insert(index, "#000000".into());
            let studies = partial.studies.as_mut().unwrap();
            for series in [
                &mut studies.upper,
                &mut studies.middle,
                &mut studies.lower,
                &mut studies.macd_histogram,
            ] {
                series.insert(index, Some(999.));
            }
        }
        handle_chart_request(&mut partial, &config, &context).unwrap();
        let reference = fs::read(scratch.path().join("clean.png")).unwrap();
        let recovered = fs::read(scratch.path().join("partial.png")).unwrap();
        assert!(
            reference == recovered,
            "skipping incomplete bars changed the rendered pixels"
        );
    }

    #[test]
    fn renders_each_request_in_the_current_configured_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let config = scratch.path().join("config.toml");
        let replacement = scratch.path().join("replacement.toml");
        let context = zmq::Context::new();
        let mut chart: ChartData = serde_json::from_str(&minimal_chart_data_json("")).unwrap();
        chart.render_only = true;
        chart.data = vec![
            vec![1_790_000_000_000., 20., 23., 18., 22., 5.],
            vec![1_790_000_300_000., 22., 25., 19., 24., 9.],
        ];
        for (directory, filename) in [("before", "first.png"), ("after", "second.png")] {
            let target = scratch.path().join(directory);
            fs::write(
                &replacement,
                format!("[charts]\ndirectory = '{}'\n", target.display()),
            )
            .unwrap();
            fs::rename(&replacement, &config).unwrap();
            chart.image_filename = Some(filename.into());
            handle_chart_request(&mut chart, &config, &context).unwrap();
            let png = fs::read(target.join(filename)).unwrap();
            assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert!(png.ends_with(b"IEND\xaeB\x60\x82"));
        }
        assert!(!scratch.path().join("before/second.png").exists());
    }

    #[test]
    fn chart_data_roundtrip_with_media_group_fields() {
        let json = minimal_chart_data_json(
            r#", "media_group_id": "g-abc", "media_group_size": 2, "media_group_index": 0"#,
        );
        let cd: ChartData = serde_json::from_str(&json).expect("deserialize must succeed");
        assert_eq!(cd.media_group_id.as_deref(), Some("g-abc"));
        assert_eq!(cd.media_group_size, Some(2));
        assert_eq!(cd.media_group_index, Some(0));
    }

    #[test]
    fn chart_data_roundtrip_without_media_group_fields() {
        let json = minimal_chart_data_json("");
        let cd: ChartData = serde_json::from_str(&json).expect("deserialize must succeed");
        assert!(cd.media_group_id.is_none());
        assert!(cd.media_group_size.is_none());
        assert!(cd.media_group_index.is_none());
    }

    #[test]
    fn chart_data_partial_media_group_fields() {
        // Only media_group_id present; the other two Option<…> fields default
        // to None thanks to #[serde(default)] — proves the partial case
        // deserializes cleanly rather than rejecting the payload.
        let json = minimal_chart_data_json(r#", "media_group_id": "g-partial""#);
        let cd: ChartData = serde_json::from_str(&json).expect("deserialize must succeed");
        assert_eq!(cd.media_group_id.as_deref(), Some("g-partial"));
        assert!(cd.media_group_size.is_none());
        assert!(cd.media_group_index.is_none());
    }

    #[test]
    fn p7_strategy_lifecycle_overlay_golden_payload() {
        let json = r##"{
            "title": "ema_regime_breakout_v8 lifecycle",
            "ticker": "tTESTADA:TESTUSD",
            "timeframe": "1m",
            "cols": ["timestamp","open","high","low","close","volume"],
            "data": [[1784073500000,100,102,99,101,10],[1784073600000,101,103,100,102,11]],
            "candle_colors": ["#00AA00","#00AA00"],
            "plots": {
                "marks": [
                    {"time":1784073500000,"position":"below","color":"#00AA00","text":"enabled","size":1.0},
                    {"time":1784073600000,"position":"above","color":"#FF8800","text":"degraded","size":1.0}
                ],
                "zones": [
                    {"x1":1784073500000,"x2":1784073600000,"y1":99.0,"y2":103.0,"color":"#00AA0020"}
                ],
                "vlines": [
                    {"time":1784073500000,"color":"#00AA00"},
                    {"time":1784073600000,"color":"#FF8800"}
                ]
            },
            "desc": "P7 start/enable/degrade/recover intervals"
        }"##;
        let chart: ChartData =
            serde_json::from_str(json).expect("P7 lifecycle chart payload must remain compatible");
        assert_eq!(chart.plots.marks.len(), 2);
        assert_eq!(chart.plots.zones.len(), 1);
        assert_eq!(chart.plots.vlines.len(), 2);
        assert_eq!(chart.plots.marks[0].text.as_deref(), Some("enabled"));
        assert_eq!(chart.plots.marks[1].text.as_deref(), Some("degraded"));
    }
}
