//! Self-health checks — the runtime twin of `tests/hardware_live.rs`.
//!
//! Every check is strictly READ-ONLY and safe to run on a production laptop.
//! Used by the GUI "Run self-check" button, `legion-cli diagnose selfcheck`,
//! and the anonymous diagnostics report.
//!
//! [`scan_faults`] complements the pass/fail checks with *anomaly detection*:
//! conditions that are legal states but usually indicate a problem (a fan
//! stalling under load, the EC charging past the configured limiter,
//! divergent temperature sources, an unwritable config directory …).
//!
//! [`run_deployment_checks`] validates install state: user group membership,
//! daemon unit enabled, udev rule applied, socket permissions, binary path.

use crate::{
    battery, comms, config, device, fans, gpu_mode, ideapad, keyboard, profile, sensors, thermal,
    undervolt,
};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

#[derive(Debug, Clone, serde::Serialize)]
pub struct SelfCheck {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// An active machine anomaly. `Critical` = hardware risk / broken core flow;
/// `Warning` = degraded or suspicious; `Info` = notable but expected in some
/// configurations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Fault {
    pub id: &'static str,
    pub severity: Severity,
    pub detail: String,
}

fn fault(id: &'static str, severity: Severity, detail: impl Into<String>) -> Fault {
    Fault {
        id,
        severity,
        detail: detail.into(),
    }
}

fn check(name: &'static str, ok: bool, detail: impl Into<String>) -> SelfCheck {
    SelfCheck {
        name,
        ok,
        detail: detail.into(),
    }
}

/// Pure: capability backends that are model-table guesses, not hardware.
fn is_placeholder_fan_backend(backend: &str) -> bool {
    backend.starts_with("profile-fallback") || backend == "none"
}

#[derive(Debug, PartialEq, Eq)]
enum FanMonitor {
    NotExposed,
    BackendUnavailable,
    ReadFailed,
    Partial,
    Readable,
}

fn fan_monitor(states: &[fans::FanRpmState], placeholder: bool) -> FanMonitor {
    use fans::FanRpmState::*;
    if states.contains(&Unreadable) {
        FanMonitor::ReadFailed
    } else if states.is_empty() || placeholder || states.iter().all(|s| *s == NotExposed) {
        FanMonitor::NotExposed
    } else if !states.contains(&Readable) {
        FanMonitor::BackendUnavailable
    } else if states.iter().any(|s| *s != Readable) {
        FanMonitor::Partial
    } else {
        FanMonitor::Readable
    }
}

fn confirmed_zero_airflow(
    hottest: f64,
    placeholder: bool,
    estimated: bool,
    readings: &[(Option<u32>, fans::FanRpmState)],
) -> bool {
    hottest.is_finite()
        && hottest >= 80.0
        && !placeholder
        && !estimated
        && !readings.is_empty()
        && readings.iter().all(|r| *r == (Some(0), fans::FanRpmState::Readable))
}

// Two nearly simultaneous diagnostics are not independent samples. Old
// samples after a pause also cannot corroborate a new measurement.
const FANS_OFF_MIN_SAMPLES: u32 = 2;
const FAN_SAMPLE_SPACING: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
struct FanZeroWindow {
    last: Option<std::time::Instant>,
    count: u32,
}

impl FanZeroWindow {
    fn observe(&mut self, now: std::time::Instant, hit: bool, max_gap: std::time::Duration) -> u32 {
        if !hit {
            *self = Self::default();
        } else if let Some(last) = self.last {
            let elapsed = now.saturating_duration_since(last);
            if elapsed > max_gap {
                self.last = Some(now);
                self.count = 1;
            } else if elapsed >= FAN_SAMPLE_SPACING {
                self.last = Some(now);
                self.count = self.count.saturating_add(1);
            }
        } else {
            self.last = Some(now);
            self.count = 1;
        }
        self.count
    }
}

fn classify_nvme(reading: sensors::NvmeReading) -> Option<Fault> {
    let t = reading.temp;
    let (warning, critical) = sensors::nvme_fault_thresholds(reading.max, reading.crit);
    if t >= critical {
        let source = if reading.crit.is_some_and(|v| (40.0..=125.0).contains(&v)) {
            "drive critical"
        } else {
            "diagnostic fallback"
        };
        Some(fault("nvme_overheat", Severity::Critical,
            format!("NVMe at {t:.2}°C (reached {source} threshold {critical:.2}°C)")))
    } else if t >= warning {
        Some(fault("nvme_hot", Severity::Warning,
            format!("NVMe at {t:.2}°C (warning from {warning:.2}°C; critical from {critical:.2}°C)")))
    } else {
        None
    }
}

fn valid_package_temp(v: f64) -> bool {
    v > 0.0 && v <= 125.0
}

fn gpu_clock_stuck(clock_mhz: f64, temp: f64, power_w: f64) -> bool {
    clock_mhz.is_finite()
        && clock_mhz > 2500.0
        && valid_package_temp(temp)
        && temp < 40.0
        && (0.0..10.0).contains(&power_w)
}

fn cool_enough_for_throttle_alert(cpu_temp: f64, threshold_mc: i32) -> bool {
    valid_package_temp(cpu_temp) && cpu_temp * 1000.0 < f64::from(threshold_mc)
}

/// Run every read-only health check. Fast (<200 ms): no sampling sleeps.
pub fn run_self_checks() -> Vec<SelfCheck> {
    log::debug!("self-checks: running");
    let mut out = Vec::new();

    // Config store loads and has a sane schema version.
    let cfg = config::get();
    out.push(check(
        "config_loads",
        cfg.version >= 4,
        format!("schema v{}", cfg.version),
    ));

    // Battery surface.
    match (battery::capacity(), battery::status()) {
        (Some(pct), _) if pct <= 100 => {
            out.push(check("battery_capacity", true, format!("{pct}%")))
        }
        (Some(pct), _) => out.push(check(
            "battery_capacity",
            false,
            format!("{pct}% out of range"),
        )),
        (None, _) => out.push(check(
            "battery_capacity",
            false,
            "battery capacity unreadable",
        )),
    }
    let status = battery::status().unwrap_or_default();
    out.push(check(
        "battery_status",
        !status.is_empty(),
        if status.is_empty() {
            "empty".into()
        } else {
            status
        },
    ));
    let (ok, detail) = battery::diagnose_charge_limit();
    out.push(check("charge_limit_state", ok, detail));

    // Fans. Profile-fallback / static placeholder channels are model-table
    // guesses, not enumerated hardware.
    let channels = fans::monitoring_channels();
    let cap_backend = fans::backend_name();
    let placeholder = is_placeholder_fan_backend(&cap_backend);
    out.push(check(
        "fans_enumerated",
        !channels.is_empty() && !placeholder,
        if placeholder {
            format!(
                "no fan hwmon: {} placeholder channel(s) from {cap_backend}",
                channels.len()
            )
        } else {
            format!("{} channel(s) via {}", channels.len(), fans::backend_name())
        },
    ));
    // A single missing RPM attribute is a capability state, not a failed
    // read; an attribute that exists but cannot be read, or no RPM backend
    // for any channel, means the fans cannot be monitored.
    let mut states = Vec::new();
    let mut detail_parts: Vec<String> = Vec::new();
    for f in &channels {
        let (rpm, state) = fans::rpm_status(f.id);
        states.push(state);
        match rpm {
            Some(rpm) => detail_parts.push(format!("fan{} {rpm} rpm", f.id)),
            None => {
                detail_parts.push(format!("fan{} {}", f.id, state.as_str()));
            }
        }
    }
    let monitor = fan_monitor(&states, placeholder);
    let status = match monitor {
        FanMonitor::NotExposed => "not exposed on this backend",
        FanMonitor::BackendUnavailable => "no RPM backend available",
        FanMonitor::ReadFailed => "RPM attribute present but unreadable",
        FanMonitor::Partial => "partial RPM readings",
        FanMonitor::Readable if fans::rpm_estimated() => "estimated (unverified EC layout)",
        FanMonitor::Readable => "RPM readable",
    };
    detail_parts.insert(0, status.into());
    out.push(check(
        "fan_rpms_readable",
        !matches!(monitor, FanMonitor::BackendUnavailable | FanMonitor::ReadFailed),
        detail_parts.join(", "),
    ));

    // Temperatures — source-agnostic: k10temp (AMD) or coretemp/x86_pkg_temp (Intel).
    let is_intel = device::detect().cpu_model.to_lowercase().contains("intel");
    let s = sensors::read_all();
    let t_ok = valid_package_temp(s.cpu_temp);
    let cpu_detail = if s.cpu_temp == 0.0 {
        // Keep failure visible; Intel path should never leave 0 if coretemp exists.
        "0.0°C: no hwmon (k10temp/coretemp/thermal) reading".into()
    } else {
        format!("{:.1}°C", s.cpu_temp)
    };
    out.push(check(
        if is_intel { "coretemp_cpu_temp" } else { "k10temp_cpu_temp" },
        t_ok,
        cpu_detail,
    ));
    out.push(check(
        "dgpu_probe",
        s.dgpu_temp == -1.0 || valid_package_temp(s.dgpu_temp),
        if s.dgpu_temp == -1.0 {
            "powered down".into()
        } else {
            format!("{:.1}°C", s.dgpu_temp)
        },
    ));
    out.push(check(
        "nvme_temps",
        s.ssd_composite.iter().all(|t| (0.0..=95.0).contains(t)),
        format!("{} drive(s)", s.ssd_composite.len()),
    ));
    out.push(check(
        "ram_temps",
        s.ram_temps.iter().all(|t| (0.0..=125.0).contains(t)),
        format!("{} module(s)", s.ram_temps.len()),
    ));

    // Spectrum / switches.
    match keyboard::rgb_brightness() {
        Some(b) => out.push(check(
            "spectrum_controller",
            b <= 9,
            format!("brightness {b}/9"),
        )),
        // Absent controller = model without per-key RGB: not a failure.
        None if !keyboard::spectrum_present() => out.push(check(
            "spectrum_controller",
            true,
            "not present on this model (no Spectrum RGB)",
        )),
        None => out.push(check(
            "spectrum_controller",
            false,
            "048d:c197 present but unreadable: udev rule / permissions",
        )),
    }
    match keyboard::camera_power() {
        Some(enabled) => out.push(check(
            "camera_switch",
            true,
            if enabled {
                "enabled (ideapad attr)"
            } else {
                "kill-switch engaged (ideapad attr)"
            },
        )),
        None => out.push(check(
            "camera_switch",
            true,
            "not exposed (physical shutter or no ideapad attr)",
        )),
    }

    for (name, toggle) in [
        ("fn_lock", ideapad::Toggle::FnLock),
        ("usb_charging", ideapad::Toggle::UsbCharging),
    ] {
        out.push(check(
            name,
            true,
            match ideapad::get(toggle) {
                Some(true) => "on (ideapad attr)",
                Some(false) => "off (ideapad attr)",
                None => "not exposed (optional)",
            },
        ));
    }

    // GPU working mode (MUX): passive only — never calls ACPI.
    let gpu = gpu_mode::status_passive();
    let (gpu_ok, gpu_detail) = gpu_mode::self_check(&gpu);
    out.push(check("gpu_mode", gpu_ok, gpu_detail));

    // Read the current value and choices from one provider; comparing
    // different handlers produces false failures on multi-driver systems.
    let (ok, detail) = profile::diagnose_profile();
    out.push(check("platform_profile", ok, detail));

    // PPT surface (informational — models differ legitimately).
    let limits = profile::gpu_ppt_limits();
    out.push(check(
        "ppt_surface",
        true,
        format!(
            "available={}, {} gpu limit(s)",
            profile::ppt_available(),
            limits.len()
        ),
    ));

    // Curve optimizer (AMD only; root-only probe degrades gracefully off-daemon).
    if is_intel {
        out.push(check(
            "curve_optimizer",
            true,
            "not applicable (Intel CPU)",
        ));
    } else {
        let co = undervolt::status();
        let is_root = unsafe { libc::geteuid() } == 0;
        let (ok, detail) =
            curve_optimizer_verdict(undervolt::applicability(), co.available, &co.reason, is_root);
        out.push(check("curve_optimizer", ok, detail));
    }

    // cpufreq inputs + dynamic scaling policy check (bounds check against hardware capability).
    match thermal::read_cur_max() {
        Some(cur) if (400_000..=10_000_000).contains(&cur) => {
            let policy: Option<u32> =
                std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
                    .ok()
                    .and_then(|raw| raw.trim().parse().ok());
            match policy {
                Some(policy_max) => {
                    let sane = cur >= 400_000 && cur <= policy_max;
                    out.push(check(
                        "cpufreq_scaling_policy",
                        sane,
                        format!("cur_max {cur} kHz (policy max {policy_max} kHz)"),
                    ));
                }
                None => out.push(check(
                    "cpufreq_scaling_policy",
                    cur >= 400_000,
                    format!("cur_max {cur} kHz (policy max unreadable)"),
                )),
            }
        }
        other => out.push(check(
            "scaling_max_freq_readable",
            other.is_some(),
            format!("{:?}", other),
        )),
    }

    // Daemon reachable and version verification (detects stale daemon running
    // an older release than the GUI/CLI client).
    let (daemon_ok, daemon_detail) = match comms::query_daemon_version() {
        Ok(v) => {
            let current = env!("CARGO_PKG_VERSION");
            if v == current {
                (true, format!("v{v}"))
            } else {
                (false, format!("v{v} (mismatch: expected v{current})"))
            }
        }
        Err(e) => {
            let responds = matches!(
                comms::send_command(comms::DaemonCommand::GetProfile),
                Ok(comms::DaemonResponse::Profile(_))
            );
            if responds {
                (
                    false,
                    format!("legacy daemon pre-v0.2.11 (client is v{})", env!("CARGO_PKG_VERSION")),
                )
            } else {
                (false, e)
            }
        }
    };
    out.push(check("daemon_version", daemon_ok, daemon_detail));

    // Socket candidates sane.
    let sane = comms::socket_candidates()
        .iter()
        .all(|p| !p.starts_with("/tmp"));
    out.push(check("socket_paths_sane", sane, String::new()));

    // Device identity present.
    let info = device::detect();
    out.push(check(
        "device_identity",
        !info.model.is_empty() && !info.machine_type.is_empty(),
        format!("{} ({})", info.model, info.machine_type),
    ));

    // Intel-only surfaces — inert on AMD, live on Intel if detected.
    out.push(check(
        "intel_pstate",
        true,
        if crate::intel::pstate_available() {
            String::from("present")
        } else if is_intel {
            String::from("not present (intel_pstate disabled)")
        } else {
            String::from("not present (AMD)")
        },
    ));
    out.push(check(
        "intel_uncore",
        true,
        if crate::intel::uncore_available() {
            String::from("present")
        } else if is_intel {
            String::from("not present (intel_uncore disabled)")
        } else {
            String::from("not present (AMD)")
        },
    ));
    out.push(check(
        "intel_msr",
        true,
        if crate::intel_msr::is_available() {
            String::from("present")
        } else if is_intel {
            String::from("not present (msr driver not loaded)")
        } else {
            String::from("not present (AMD)")
        },
    ));

    let passed = out.iter().filter(|c| c.ok).count();
    log::debug!("self-checks: done: {passed}/{} passed", out.len());
    out
}

/// Curve Optimizer self-check verdict. Only fails when it is applicable
/// (validated AMD machine with ryzen_smu present) and the probe still broke.
fn curve_optimizer_verdict(
    applicable: Result<(), String>,
    available: bool,
    reason: &str,
    is_root: bool,
) -> (bool, String) {
    if let Err(why) = applicable {
        return (true, format!("not applicable / optional driver not installed: {why}"));
    }
    if available {
        (true, format!("available ({reason})"))
    } else if is_root {
        (false, format!("root probe failed: {reason}"))
    } else {
        (true, format!("unavailable without root (expected): {reason}"))
    }
}

// ═══ Machine fault detection (anomalies, distinct from pass/fail) ═════════

/// Scan for active machine anomalies. Read-only; typical cost is one
/// `sensors::read_all()` plus a handful of fan/battery reads.
pub fn scan_faults() -> Vec<Fault> {
    log::debug!("fault scan: running");
    let mut out = Vec::new();
    let s = sensors::read_all();

    // Use the same tachometer sample for both fault decisions. Unknown and
    // unverified EC estimates are not confirmation of a stopped fan.
    let channels = fans::monitoring_channels();
    let rpm_backend = fans::backend_name();
    let readings: Vec<_> = channels.iter().map(|f| fans::rpm_status(f.id)).collect();
    let stable_backend = rpm_backend == fans::backend_name();
    let placeholder = is_placeholder_fan_backend(&rpm_backend);
    let estimated = fans::rpm_estimated();
    if stable_backend && !estimated && !placeholder && fans::rpm_matches_control_backend(&rpm_backend) {
        for (f, &(rpm, state)) in channels.iter().zip(&readings) {
            let (Some(target), Some(rpm), fans::FanRpmState::Readable) =
                (fans::read_target(f.id), rpm, state)
            else {
                continue;
            };
            if target > 0 && target >= f.min_rpm && rpm.saturating_add(200) < f.min_rpm {
                out.push(fault(
                    "fan_stalled_under_target",
                    Severity::Critical,
                    format!("fan {} told to spin {} rpm but reads {} (min {})",
                        f.id, target, rpm, f.min_rpm),
                ));
            }
        }
    }

    let hottest = [s.cpu_temp, s.dgpu_temp].into_iter()
        .filter(|&t| valid_package_temp(t))
        .fold(f64::NEG_INFINITY, f64::max);
    static FANS_OFF: Mutex<Option<(String, FanZeroWindow)>> = Mutex::new(None);
    let hit = stable_backend && confirmed_zero_airflow(hottest, placeholder, estimated, &readings);
    let streak = {
        let mut active = FANS_OFF.lock().unwrap_or_else(|e| e.into_inner());
        let (source, window) = active.get_or_insert_with(|| (rpm_backend.clone(), FanZeroWindow::default()));
        if *source != rpm_backend {
            source.clone_from(&rpm_backend);
            *window = FanZeroWindow::default();
        }
        let interval = u64::from(config::get().diagnostics.auto_interval_secs.clamp(15, 3600));
        window.observe(std::time::Instant::now(), hit, std::time::Duration::from_secs(interval * 2 + 15))
    };
    if streak >= FANS_OFF_MIN_SAMPLES {
        out.push(fault(
            "fans_off_while_hot",
            Severity::Warning,
            format!(
                "package at {hottest:.0}°C; {} reports all fans at 0 rpm ({streak} spaced scans); verify airflow",
                rpm_backend
            ),
        ));
    } else if streak > 0 {
        log::debug!("fault scan: fans read 0 rpm at {hottest:.0}°C: sample {streak}/{FANS_OFF_MIN_SAMPLES}");
    }

    // ── NVMe thermals ────────────────────────────────────────────────────
    out.extend(sensors::nvme_readings().into_iter().filter_map(classify_nvme));

    // ── Battery degradation ─────────────────────────────────────────────
    if let Some(h) = battery::health_pct() {
        if h < 40.0 {
            out.push(fault(
                "battery_degraded",
                Severity::Critical,
                format!("battery health {h:.0}%"),
            ));
        } else if h < 60.0 {
            out.push(fault(
                "battery_worn",
                Severity::Warning,
                format!("battery health {h:.0}%"),
            ));
        }
    }

    // ── EC charging past the configured limiter ─────────────────────────
    let limit = battery::charge_limit_pct();
    if limit < 100 {
        if let (Some(pct), Some(status)) = (battery::capacity(), battery::status()) {
            if status == "Charging" && pct > limit && pct < 100 {
                out.push(fault(
                    "charging_past_limiter",
                    Severity::Warning,
                    format!("charging at {pct}% with limiter set to {limit}%"),
                ));
            }
        }
    }

    // ── Limiter interfaces disagree (legacy bit vs charge_types) ────────
    if let (Some(cons), Some(types)) = (battery::conservation_mode(), battery::charge_types()) {
        let long_life = types.contains("[Long_Life]");
        if cons != long_life {
            out.push(fault(
                "limiter_interfaces_disagree",
                Severity::Warning,
                format!(
                    "conservation_mode={} but charge_types selection is [{}]",
                    u8::from(cons),
                    types.split('[').nth(1).and_then(|s| s.split(']').next()).unwrap_or("?")
                ),
            ));
        }
    }

    // ── EC CPU temp diverging from k10temp while under load ─────────────
    // ec_cpu == 0.0 on machines without an EC hwmon backend = no data.
    if s.ec_cpu > 1.0 && s.cpu_temp > 50.0 && (s.ec_cpu - s.cpu_temp).abs() > 12.0 {
        out.push(fault(
            "ec_cpu_temp_divergence",
            Severity::Warning,
            format!(
                "EC reports {:.1}°C vs k10temp {:.1}°C (>12° apart under load)",
                s.ec_cpu, s.cpu_temp
            ),
        ));
    }

    // ── dGPU telemetry partially degraded ───────────────────────────────
    if s.dgpu_clock > 500.0 && s.dgpu_power == -1.0 {
        out.push(fault(
            "dgpu_telemetry_partial",
            Severity::Info,
            "dGPU reports clocks but no power draw".to_string(),
        ));
    }

    // Inspect the same path as the settings writer, without creating directories
    // or a probe file. An absent but creatable directory is a normal first run.
    if let Some(f) = check_config_storage(&config::config_location().0, check_access) {
        out.push(f);
    }

    // ── Frequency capped without thermal cause ─────────────────────────
    let cfg = config::get().thermal;
    if cfg.enabled {
        if let Some(cur) = thermal::read_cur_max() {
            // Cap threshold must respect THIS CPU's ceiling — MAX_FULL is the
            // 5.46 GHz reference (9955HX3D); a 4.28 GHz APU parked at its own
            // policy max is not "throttled" (IdeaPad fleet false-positive).
            let policy_max =
                std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(thermal::MAX_FULL);
            let cap_threshold = policy_max.saturating_sub(100_000);
            let restore_mc = (cfg.max_temp as i32 - 7) * 1000;
            // Only flag when the CPU is genuinely cool — not when the thermal
            // governor is holding a prior cap in the restore hysteresis band
            // (fleet false-positive ~82°C on Legion while fans spin normally).
            let cold_enough_mc = restore_mc - 15_000;
            if cur < cap_threshold && cool_enough_for_throttle_alert(s.cpu_temp, cold_enough_mc) {
                out.push(fault(
                    "throttled_without_heat",
                    Severity::Warning,
                    format!(
                        "capped at {cur} kHz while CPU is {:.1}°C (restore {:.0}°C)",
                        s.cpu_temp,
                        restore_mc as f64 / 1000.0
                    ),
                ));
            }
        }
    }

    // ── Error burst in the recent log window ────────────────────────────
    let entries = crate::logging::recent_logs(200);
    let errors = entries.iter().filter(|e| e.level == "ERROR").count();
    if errors >= 10 {
        out.push(fault(
            "log_error_burst",
            Severity::Warning,
            format!("{errors} errors in the last 200 log lines"),
        ));
    }

    // ── iGPU temp anomaly ────────────────────────────────────────────────
    if s.igpu_edge >= 95.0 {
        out.push(fault(
            "igpu_overheat",
            Severity::Critical,
            format!("iGPU edge temp {:.1}°C: thermal emergency", s.igpu_edge),
        ));
    }

    // ── EC GPU temp divergence from nvidia-smi ───────────────────────────
    if s.ec_gpu > 1.0 && s.dgpu_temp > 50.0 && (s.ec_gpu - s.dgpu_temp).abs() > 15.0 {
        out.push(fault(
            "ec_gpu_temp_divergence",
            Severity::Warning,
            format!(
                "EC GPU {:.1}°C vs nvidia-smi {:.1}°C (>15° apart)",
                s.ec_gpu, s.dgpu_temp
            ),
        ));
    }

    // ── RAM overheat (DDR5 SPD5118 throttles at 85°C) ────────────────────
    for (i, t) in s.ram_temps.iter().enumerate() {
        if *t >= 80.0 {
            out.push(fault(
                "ram_overheat",
                Severity::Warning,
                format!("DIMM {} at {:.0}°C: SPD throttle imminent", i, t),
            ));
        }
    }

    // ── dGPU clock stuck at max while cool (possible driver issue) ──────
    if gpu_clock_stuck(s.dgpu_clock, s.dgpu_temp, s.dgpu_power) {
        out.push(fault(
            "dgpu_clock_stuck",
            Severity::Info,
            format!(
                "dGPU at {} MHz with {:.1} W draw and {:.1}°C: possible stuck clocks",
                s.dgpu_clock, s.dgpu_power, s.dgpu_temp
            ),
        ));
    }

    // ── System uptime extremely long (kernel resource leak risk) ────────
    let uptime_secs = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0);
    if uptime_secs > 90.0 * 24.0 * 3600.0 {
        out.push(fault(
            "system_uptime_extreme",
            Severity::Info,
            format!(
                "system up for {:.0} days: consider rebooting to reset hardware state",
                uptime_secs / 86400.0
            ),
        ));
    }

    // ── Memory pressure (available < 256 MB) ────────────────────────────
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
        if let Some(line) = meminfo.lines().find(|l| l.starts_with("MemAvailable:")) {
            if let Some(kb) = line
                .split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
            {
                if kb < 262_144 {
                    out.push(fault(
                        "memory_pressure",
                        Severity::Warning,
                        format!("only {} MB available", kb / 1024),
                    ));
                }
            }
        }
    }

    let criticals = out
        .iter()
        .filter(|f| f.severity == Severity::Critical)
        .count();
    let warnings = out
        .iter()
        .filter(|f| f.severity == Severity::Warning)
        .count();
    let infos = out.iter().filter(|f| f.severity == Severity::Info).count();
    log::debug!("fault scan: done: {criticals} critical / {warnings} warning / {infos} info");
    out
}

fn check_access(path: &std::path::Path, mode: libc::c_int) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is a NUL-terminated C string valid for this call.
    if unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), mode, libc::AT_EACCESS) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn check_config_storage(
    path: &std::path::Path,
    access: impl Fn(&std::path::Path, libc::c_int) -> std::io::Result<()>,
) -> Option<Fault> {
    use std::io::ErrorKind::NotFound;
    let dir = path.parent()?;
    let result = (|| {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => access(path, libc::R_OK)?,
            Ok(_) => return Err(std::io::Error::other("settings path is not a regular file")),
            Err(e) if e.kind() == NotFound => (),
            Err(e) => return Err(e),
        }

        for ancestor in dir.ancestors() {
            let ancestor = if ancestor.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                ancestor
            };
            match std::fs::metadata(ancestor) {
                Ok(meta) if meta.is_dir() => {
                    return access(ancestor, libc::W_OK | libc::X_OK);
                }
                Ok(_) => return Err(std::io::Error::other("config parent is not a directory")),
                Err(e) if e.kind() == NotFound => (),
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::other("no config parent found"))
    })();
    result.err().map(|e| fault(
        "config_dir_unwritable",
        Severity::Critical,
        format!("cannot access settings storage: {e}"),
    ))
}

// ─── Deployment / install-state checks ───────────────────────────────────

/// Current user is a member of the named group (supplementary + effective).
fn user_in_group(group: &str) -> bool {
    let cname = match std::ffi::CString::new(group) {
        Ok(c) => c,
        Err(_) => {
            log::debug!("user_in_group('{group}'): not a valid group name");
            return false;
        }
    };
    let gr = unsafe { libc::getgrnam(cname.as_ptr()) };
    if gr.is_null() {
        log::debug!("user_in_group('{group}'): group not found");
        return false;
    }
    let gid = unsafe { (*gr).gr_gid };
    log::debug!("user_in_group('{group}'): found gid {gid}");
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if n <= 0 {
        log::debug!("user_in_group('{group}'): no supplementary groups");
        return false;
    }
    let mut gids = vec![0u32; n as usize];
    let n = unsafe { libc::getgroups(n as i32, gids.as_mut_ptr() as *mut libc::gid_t) };
    let member = n > 0 && gids[..n as usize].contains(&gid);
    log::debug!("user_in_group('{group}'): member={member}");
    member
}

fn daemon_unit_enabled() -> Option<bool> {
    let out = std::process::Command::new("systemctl")
        .args(["is-enabled", "legion-control.service"])
        .output()
        .ok()?;
    let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
    log::debug!("daemon_unit_enabled: systemctl reports '{state}'");
    Some(state == "enabled")
}

fn hidraw_spectrum_node() -> Option<(std::path::PathBuf, u32)> {
    let dir = std::fs::read_dir("/sys/class/hidraw").ok()?;
    let mut scanned = 0usize;
    for entry in dir.flatten() {
        scanned += 1;
        let uevent = entry.path().join("device/uevent");
        let content = std::fs::read_to_string(&uevent).unwrap_or_default();
        if content.contains("048D") && content.contains("C197") {
            let devnode = std::path::Path::new("/dev").join(entry.file_name());
            let mode = devnode.metadata().ok()?.permissions().mode();
            log::debug!(
                "hidraw_spectrum_node: match {} after scanning {scanned} node(s)",
                devnode.display()
            );
            return Some((devnode, mode & 0o777));
        }
    }
    log::debug!("hidraw_spectrum_node: no match in {scanned} node(s)");
    None
}

/// Validate install state: user group membership, daemon unit enabled,
/// udev rule applied, socket permissions, binary location. Read-only.
pub fn run_deployment_checks() -> Vec<SelfCheck> {
    log::debug!("deployment checks: running");
    let mut out = Vec::new();

    // User in `legion` group (socket access).
    let in_group = user_in_group("legion");
    let is_root = unsafe { libc::geteuid() } == 0;
    out.push(check(
        "user_in_legion_group",
        in_group || is_root,
        if is_root {
            String::from("running as root")
        } else if in_group {
            String::from("member of legion group")
        } else {
            String::from("not in legion group: sudo usermod -aG legion $USER")
        },
    ));

    // Daemon systemd unit enabled.
    match daemon_unit_enabled() {
        Some(true) => out.push(check("daemon_unit_enabled", true, "enabled")),
        Some(false) => out.push(check(
            "daemon_unit_enabled",
            false,
            "not enabled: systemctl enable legion-control",
        )),
        None => out.push(check(
            "daemon_unit_enabled",
            false,
            "systemctl unavailable".to_string(),
        )),
    }

    // Spectrum udev rule applied.
    match hidraw_spectrum_node() {
        Some((node, mode)) => {
            let accessible = mode & 0o640 == 0o640 || mode & 0o006 != 0;
            out.push(check(
                "spectrum_udev_rule",
                accessible,
                format!("{} mode {:o}", node.display(), mode),
            ));
        }
        None => out.push(check(
            "spectrum_udev_rule",
            true,
            "Spectrum controller absent (optional)".to_string(),
        )),
    }

    // Socket permissions sane (not world-writable).
    let sock = std::path::Path::new(comms::SYSTEM_SOCKET);
    if sock.exists() {
        let mode = sock.metadata().map(|m| m.permissions().mode()).unwrap_or(0);
        out.push(check(
            "socket_permissions",
            mode & 0o006 == 0,
            format!("mode {:o}", mode),
        ));
    } else {
        out.push(check(
            "socket_permissions",
            true,
            "socket absent (daemon off?)".to_string(),
        ));
    }

    // Binary location sanity.
    let bin_ok = std::path::Path::new("/usr/local/bin/legion-daemon").exists()
        || std::path::Path::new("/usr/bin/legion-daemon").exists();
    out.push(check(
        "binary_location",
        bin_ok,
        if bin_ok {
            "installed".to_string()
        } else {
            "legion-daemon binary not found".to_string()
        },
    ));

    // ryzen_smu module loaded (optional on supported AMD, not applicable on Intel).
    let is_amd = device::detect()
        .cpu_model
        .to_ascii_uppercase()
        .contains("AMD");
    if is_amd {
        let smu = std::path::Path::new("/sys/kernel/ryzen_smu_drv").exists();
        // Optional driver: absence is not a failure.
        out.push(check(
            "ryzen_smu_module",
            true,
            if smu {
                "loaded".to_string()
            } else {
                "not installed (optional, Curve Optimizer only)".to_string()
            },
        ));
    } else {
        out.push(check(
            "ryzen_smu_module",
            true,
            "not applicable (Intel CPU)".to_string(),
        ));
    }

    let passed = out.iter().filter(|c| c.ok).count();
    log::debug!("deployment checks: done: {passed}/{} passed", out.len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fans::FanRpmState::{BackendUnavailable, NotExposed, Readable, Unreadable};
    use super::curve_optimizer_verdict as verdict;

    #[test]
    fn curve_optimizer_not_applicable_is_ok() {
        let (ok, d) = verdict(Err("driver not loaded".into()), false, "x", true);
        assert!(ok && d.contains("not applicable"), "{d}");
        let (ok, _) = verdict(Err("codename 14 not validated".into()), false, "x", false);
        assert!(ok);
    }

    #[test]
    fn curve_optimizer_fails_only_when_applicable_and_broken() {
        assert!(verdict(Ok(()), true, "ok", true).0);
        assert!(!verdict(Ok(()), false, "smu read failed", true).0);
        // Non-root cannot run the probe: expected, not a failure.
        assert!(verdict(Ok(()), false, "needs root", false).0);
    }

    #[test]
    fn distinguishes_unsupported_missing_partial_and_broken_rpm() {
        assert_eq!(fan_monitor(&[BackendUnavailable], true), FanMonitor::NotExposed);
        assert_eq!(fan_monitor(&[NotExposed], false), FanMonitor::NotExposed);
        assert_eq!(fan_monitor(&[BackendUnavailable], false), FanMonitor::BackendUnavailable);
        assert_eq!(fan_monitor(&[Readable, Unreadable], false), FanMonitor::ReadFailed);
        assert_eq!(fan_monitor(&[Readable, NotExposed], false), FanMonitor::Partial);
        assert_eq!(fan_monitor(&[Readable, Readable], false), FanMonitor::Readable);
    }

    #[test]
    fn distinguishes_confirmed_zero_rpm_from_unavailable_or_estimated_rpm() {
        let zeros = [(Some(0), Readable), (Some(0), Readable)];
        assert!(confirmed_zero_airflow(96.0, false, false, &zeros));
        assert!(!confirmed_zero_airflow(79.9, false, false, &zeros));
        assert!(!confirmed_zero_airflow(96.0, false, true, &zeros));
        assert!(!confirmed_zero_airflow(96.0, true, false, &zeros));
        assert!(!confirmed_zero_airflow(96.0, false, false, &[]));
        for other in [(Some(1500), Readable), (None, Unreadable), (None, NotExposed), (None, BackendUnavailable)] {
            assert!(!confirmed_zero_airflow(96.0, false, false, &[zeros[0], other]));
        }
    }

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let i = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "legion-storage-{}-{i}-{}", std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path { &self.0 }
    }

    impl Drop for TestDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn config_storage_handles_first_run_without_touching_disk() {
        let tmp = TestDir::new();
        let file = tmp.path().join("legion-control/settings.json");
        assert!(check_config_storage(&file, check_access).is_none());
        assert!(!file.parent().unwrap().exists());
        std::fs::create_dir(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"preserve").unwrap();
        assert!(check_config_storage(&file, check_access).is_none());
        assert_eq!(std::fs::read(&file).unwrap(), b"preserve");
        assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn config_storage_reports_denial_or_non_directory() {
        let tmp = TestDir::new();
        let file = tmp.path().join("legion-control/settings.json");
        let denied = check_config_storage(&file, |dir, mode| {
            assert_eq!(dir, tmp.path());
            assert_eq!(mode, libc::W_OK | libc::X_OK);
            Err(std::io::Error::from_raw_os_error(libc::EACCES))
        }).unwrap();
        assert_eq!(denied.id, "config_dir_unwritable");
        std::fs::write(file.parent().unwrap(), b"not a directory").unwrap();
        assert_eq!(check_config_storage(&file, check_access).unwrap().id, "config_dir_unwritable");
    }

    #[test]
    fn placeholder_fan_backends_are_not_enumerated_hardware() {
        assert!(is_placeholder_fan_backend("profile-fallback (GKCN)"));
        assert!(is_placeholder_fan_backend("none"));
        assert!(!is_placeholder_fan_backend("lenovo_wmi_other"));
        assert!(!is_placeholder_fan_backend("legion_hwmon"));
        assert!(!is_placeholder_fan_backend("ec-fallback"));
    }

    #[test]
    fn missing_package_readings_cannot_be_used_as_cool_temperatures() {
        for temp in [-1.0, 0.0, f64::NAN, f64::INFINITY] {
            assert!(!valid_package_temp(temp));
            assert!(!gpu_clock_stuck(3000.0, temp, 5.0));
            assert!(!cool_enough_for_throttle_alert(temp, 65_000));
        }
        assert!(!gpu_clock_stuck(3000.0, 36.0, -1.0));
        assert!(!gpu_clock_stuck(3000.0, 36.0, f64::NAN));
        assert!(gpu_clock_stuck(3000.0, 36.0, 5.0));
        assert!(cool_enough_for_throttle_alert(50.0, 65_000));
    }

    #[test]
    fn replay_yogafan_hot_zeros_still_warn_but_cold_missing_or_rotating_fans_reset() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let gap = Duration::from_secs(135);
        let mut w = FanZeroWindow::default();
        let zeros = [(Some(0), Readable), (Some(0), Readable)];
        let valid = |temp, readings: &[_]| confirmed_zero_airflow(temp, false, false, readings);
        let mut step = |seconds, hit| w.observe(now + Duration::from_secs(seconds), hit, gap);
        // Distil the hot 0 RPM captures from Bazzite and openSUSE, without IDs.
        assert_eq!(step(0, valid(96.0, &zeros)), 1);
        assert_eq!(step(1, valid(96.0, &zeros)), 1, "same short-lived read");
        assert_eq!(step(61, valid(101.375, &zeros)), 2, "fresh and still hot");
        assert_eq!(step(122, valid(72.0, &zeros)), 0);
        let unknown = [zeros[0], (None, BackendUnavailable)];
        assert_eq!(step(183, valid(96.0, &unknown)), 0);
        assert_eq!(step(244, valid(96.0, &zeros)), 1);
        assert_eq!(step(1000, valid(96.0, &zeros)), 1, "stale history does not count");
        assert_eq!(step(1061, valid(96.0, &[zeros[0], (Some(1800), Readable)])), 0);
    }

    #[test]
    fn replay_loq_nvme_warning_and_actual_critical_threshold() {
        let reading = |temp| sensors::NvmeReading { temp, max: Some(81.85), crit: Some(84.85) };
        let observed = classify_nvme(reading(83.85)).unwrap();
        assert_eq!((observed.id, observed.severity), ("nvme_hot", Severity::Warning));
        assert!(observed.detail.contains("critical from 84.85"));
        let over_limit = classify_nvme(reading(84.85)).unwrap();
        assert_eq!((over_limit.id, over_limit.severity), ("nvme_overheat", Severity::Critical));
        assert!(classify_nvme(reading(40.85)).is_none());
    }
}
