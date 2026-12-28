// SPDX-License-Identifier: GPL-3.0-only

use std::str::FromStr;
use std::sync::OnceLock;

use anyhow::Result;

#[cfg(feature = "systemd")]
use tracing::warn;
use tracing::{debug, info};
#[cfg(feature = "systemd")]
use tracing_journald as journald;
use tracing_subscriber::{EnvFilter, filter::Directive, fmt, prelude::*};

/// Lock-free KMS frame timing and dynamic triple-buffering telemetry handles.
#[derive(Debug)]
pub struct KmsIcuMetrics {
    pub render_elements_us: alphonso_icu::Histogram,
    pub render_draw_us: alphonso_icu::Histogram,
    pub submit_us: alphonso_icu::Histogram,
    pub present_us: alphonso_icu::Histogram,
    pub triple_buffered: alphonso_icu::Gauge,
    pub triple_promotions_total: alphonso_icu::Counter,
    pub missed_vblanks_total: alphonso_icu::Counter,
    pub frames_presented_total: alphonso_icu::Counter,
}

static ICU_GUARD: OnceLock<alphonso_icu::Icu> = OnceLock::new();
static KMS_METRICS: OnceLock<KmsIcuMetrics> = OnceLock::new();

/// Returns lock-free KMS telemetry handles when `alphonso-icu` is active.
pub fn kms_metrics() -> Option<&'static KmsIcuMetrics> {
    KMS_METRICS.get()
}

pub fn init_logger() -> Result<()> {
    let level = if cfg!(debug_assertions) {
        "debug"
    } else {
        "warn"
    };
    let default_directives = format!(
        "{base},cosmic_text=error,calloop=error,smithay={level},cosmic_comp={level}",
        base = if cfg!(debug_assertions) {
            "info"
        } else {
            "warn"
        }
    );

    let mut icu_spec = alphonso_icu::ProcessSpec::new("cosmic-comp", env!("CARGO_PKG_VERSION"));
    icu_spec.default_filter = default_directives;

    if let Ok(icu) = alphonso_icu::init(icu_spec) {
        let reg = icu.metrics();
        let handles = KmsIcuMetrics {
            render_elements_us: reg.histogram("kms.render_elements_us"),
            render_draw_us: reg.histogram("kms.render_draw_us"),
            submit_us: reg.histogram("kms.submit_us"),
            present_us: reg.histogram("kms.present_us"),
            triple_buffered: reg.gauge("kms.triple_buffered"),
            triple_promotions_total: reg.counter("kms.triple_promotions_total"),
            missed_vblanks_total: reg.counter("kms.missed_vblanks_total"),
            frames_presented_total: reg.counter("kms.frames_presented_total"),
        };
        let _ = KMS_METRICS.set(handles);
        let _ = ICU_GUARD.set(icu);
    } else {
        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| {
                EnvFilter::new(if cfg!(debug_assertions) {
                    "info"
                } else {
                    "warn"
                })
            })
            .add_directive(Directive::from_str("cosmic_text=error").unwrap())
            .add_directive(Directive::from_str("calloop=error").unwrap())
            .add_directive(Directive::from_str(&format!("smithay={level}")).unwrap())
            .add_directive(Directive::from_str(&format!("cosmic_comp={level}")).unwrap());

        let fmt_layer = fmt::layer().compact();

        #[cfg(feature = "systemd")]
        match journald::layer() {
            Ok(journald_layer) => tracing_subscriber::registry()
                .with(fmt_layer)
                .with(journald_layer)
                .with(filter)
                .init(),
            Err(err) => {
                tracing_subscriber::registry()
                    .with(fmt_layer)
                    .with(filter)
                    .init();
                warn!(?err, "Failed to init journald logging.");
            }
        };
        #[cfg(not(feature = "systemd"))]
        tracing_subscriber::registry()
            .with(fmt_layer)
            .with(filter)
            .init();
    }

    log_panics::init();

    info!("Version: {}", std::env!("CARGO_PKG_VERSION"));
    if cfg!(feature = "debug") {
        debug!(
            "Debug build ({})",
            std::option_env!("GIT_HASH").unwrap_or("Unknown")
        );
    }

    Ok(())
}
