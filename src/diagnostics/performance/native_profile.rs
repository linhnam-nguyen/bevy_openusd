//! Opt-in CPU wall-time and throughput measurements for the Native owner.
//! Completion-observation latency includes scheduling; it is not GPU timestamp time.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SAMPLES: usize = 4096;

/// Diagnostic modes deliberately stop before selected delivery stages. They
/// never acknowledge a configuration as displayed or enable input on an unseen frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NativeDiagnosticMode {
    #[default]
    Full,
    RenderOnly,
    RenderOnlyPipelined,
    ExportOnly,
    CopyOnly,
}

impl NativeDiagnosticMode {
    pub(crate) fn from_environment() -> Result<Self, String> {
        match std::env::var("USDHUB_NATIVE_DIAGNOSTIC_MODE") {
            Ok(value) => match value.as_str() {
                "full" => Ok(Self::Full),
                "render-only" => Ok(Self::RenderOnly),
                "render-only-pipelined" => Ok(Self::RenderOnlyPipelined),
                "export-only" => Ok(Self::ExportOnly),
                "copy-only" => Ok(Self::CopyOnly),
                _ => Err(format!("Unknown USDHUB_NATIVE_DIAGNOSTIC_MODE: {value}")),
            },
            Err(std::env::VarError::NotPresent) => Ok(Self::Full),
            Err(error) => Err(format!("Invalid Native diagnostic mode: {error}")),
        }
    }

    pub(crate) fn render_only(self) -> bool {
        matches!(self, Self::RenderOnly | Self::RenderOnlyPipelined)
    }
}

#[derive(Default)]
struct TimingSamples {
    values: Vec<Duration>,
    omitted: u64,
}

/// Bounded local counters. No I/O or allocation on the disabled path. When
/// enabled, emit one report per two-second window, not per frame.
pub(crate) struct NativeProfile {
    enabled: bool,
    scope: &'static str,
    started: Instant,
    timings: BTreeMap<&'static str, TimingSamples>,
    counters: BTreeMap<&'static str, u64>,
}

impl NativeProfile {
    pub(crate) fn new(scope: &'static str, mode: NativeDiagnosticMode) -> Self {
        Self {
            enabled: std::env::var_os("USDHUB_NATIVE_PROFILE").is_some()
                || mode != NativeDiagnosticMode::Full,
            scope,
            started: Instant::now(),
            timings: BTreeMap::new(),
            counters: BTreeMap::new(),
        }
    }

    pub(crate) fn enabled(&self) -> bool { self.enabled }

    pub(crate) fn start(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }

    pub(crate) fn elapsed(&mut self, name: &'static str, started: Option<Instant>) {
        if let Some(started) = started { self.duration(name, started.elapsed()); }
    }

    pub(crate) fn duration(&mut self, name: &'static str, duration: Duration) {
        if !self.enabled { return; }
        let samples = self.timings.entry(name).or_default();
        if samples.values.len() < MAX_SAMPLES {
            samples.values.push(duration);
        } else {
            samples.omitted = samples.omitted.saturating_add(1);
        }
    }

    pub(crate) fn count(&mut self, name: &'static str, count: u64) {
        if self.enabled {
            let counter = self.counters.entry(name).or_default();
            *counter = counter.saturating_add(count);
        }
    }

    pub(crate) fn report_if_due(&mut self) {
        if !self.enabled { return; }
        let now = Instant::now();
        let elapsed = now.duration_since(self.started);
        if elapsed < REPORT_INTERVAL { return; }
        let seconds = elapsed.as_secs_f64();
        let mut line = format!("[native-profile] scope={} window_s={seconds:.3}", self.scope);
        use std::fmt::Write as _;
        for (name, count) in &self.counters {
            let _ = write!(line, " {name}_count={count} {name}_per_s={:.2}", *count as f64 / seconds);
        }
        for (name, samples) in &mut self.timings {
            let values = &mut samples.values;
            if values.is_empty() { continue; }
            values.sort_unstable();
            let n = values.len();
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            let mean = values.iter().map(|d| ms(*d)).sum::<f64>() / n as f64;
            let p95 = (n * 95).div_ceil(100) - 1;
            let _ = write!(line, " {name}_n={n} {name}_mean_ms={mean:.3} {name}_p50_ms={:.3} {name}_p95_ms={:.3} {name}_max_ms={:.3} {name}_omitted={}",
                ms(values[(n - 1) / 2]), ms(values[p95]), ms(values[n - 1]), samples.omitted);
        }
        eprintln!("{line}");
        self.timings.clear();
        self.counters.clear();
        self.started = now;
    }
}

/// Trusted process-local benchmark overrides. They do not persist a product
/// preference and may only be enabled with an explicit diagnostic-mode value.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NativeBenchmarkOverrides {
    resolution: Option<(u32, u32)>,
    fps: Option<Option<u32>>,
    vsync: Option<bool>,
}

impl NativeBenchmarkOverrides {
    pub(crate) fn new(resolution: Option<(u32, u32)>, fps: Option<Option<u32>>, vsync: Option<bool>) -> Self {
        Self { resolution, fps, vsync }
    }

    pub(crate) fn from_environment() -> Result<Self, String> {
        let resolution = optional_env("USDHUB_NATIVE_BENCHMARK_RESOLUTION")?
            .map(|value| -> Result<(u32, u32), String> {
                let (width, height) = value.split_once('x').ok_or("Expected WIDTHxHEIGHT")?;
                Ok((width.parse().map_err(|_| "Invalid benchmark width")?,
                    height.parse().map_err(|_| "Invalid benchmark height")?))
            }).transpose()?;
        let fps = optional_env("USDHUB_NATIVE_BENCHMARK_FPS")?
            .map(|value| -> Result<Option<u32>, String> {
                if value == "uncapped" { Ok(None) } else {
                    value.parse().map(Some).map_err(|_| "Invalid benchmark FPS".into())
                }
            }).transpose()?;
        let vsync = optional_env("USDHUB_NATIVE_BENCHMARK_VSYNC")?
            .map(|value| match value.as_str() {
                "on" => Ok(true),
                "off" => Ok(false),
                _ => Err("Benchmark VSync must be on or off".to_owned()),
            }).transpose()?;
        if (resolution.is_some() || fps.is_some() || vsync.is_some())
            && std::env::var_os("USDHUB_NATIVE_DIAGNOSTIC_MODE").is_none() {
            return Err("Benchmark overrides require explicit USDHUB_NATIVE_DIAGNOSTIC_MODE".into());
        }
        Ok(Self::new(resolution, fps, vsync))
    }

    pub(crate) fn resolution_override(&self) -> Option<(u32, u32)> { self.resolution }
    pub(crate) fn fps_locked(&self) -> bool { self.fps.is_some() }
    pub(crate) fn vsync_locked(&self) -> bool { self.vsync.is_some() }

    pub(crate) fn normalize(&self, configuration: viewport_protocol::native::NativeViewportConfiguration)
        -> Result<viewport_protocol::native::NativeViewportConfiguration, crate::app::hosts::native::NativeError> {
        use crate::app::hosts::native::{NativeError, NativeErrorKind};
        // Validate the unmodified request first; an override is not a way to
        // bypass the ordinary protocol validation contract.
        let mut configuration = configuration.normalized().map_err(|error| NativeError::caused_by(
            NativeErrorKind::InvalidConfiguration, "Invalid Native configuration", error))?;
        if let Some((width, height)) = self.resolution {
            configuration.metrics.requested_width = width;
            configuration.metrics.requested_height = height;
        }
        if let Some(fps) = self.fps { configuration.metrics.preferred_fps = fps; }
        if let Some(vsync) = self.vsync { configuration.vsync = vsync; }
        let configuration = configuration.normalized().map_err(|error| NativeError::caused_by(
            NativeErrorKind::InvalidConfiguration, "Invalid Native configuration", error))?;
        if self.resolution.is_some_and(|size| size != (configuration.metrics.requested_width, configuration.metrics.requested_height)) {
            return Err(NativeError::new(NativeErrorKind::InvalidConfiguration,
                "Requested fixed benchmark resolution would be normalized to a different size"));
        }
        Ok(configuration)
    }

}

fn optional_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(format!("Invalid {name}: {error}")),
    }
}
