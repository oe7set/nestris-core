//! Machine readings of the station PC: CPU clock per core, how much of the
//! time the CPU ran at full clock, temperatures, power (only where the
//! hardware reports it), memory, pressure, the CPU share of the station and
//! its ffmpeg, and the free space for recordings. Published as `host` in the
//! status payload (`docs/STATION.md`, since 0.5.0).
//!
//! Everything comes from world-readable files under `/proc` and `/sys`, which
//! the hardened systemd unit still lets the `nestris` user read. Shares and
//! rates are deltas between two samples (one per status message), so the
//! first sample after start has `None` for them. Elsewhere than Linux no
//! sample is taken at all.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;

/// `host` in `<base>/status`.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Host {
    /// `model name` from `/proc/cpuinfo`.
    pub cpu_model: Option<String>,
    pub cores: usize,
    /// Current clock per core in MHz: `scaling_cur_freq`, which acpi-cpufreq
    /// and intel_pstate measure (APERF/MPERF), so a hardware throttle shows.
    /// (`cpufreq/stats/time_in_state` does not: it counts the clock the
    /// kernel asked for, 100 % at full clock on a station held at 800 MHz.)
    pub cpu_mhz: Vec<u32>,
    /// Highest clock the CPU supports.
    pub cpu_mhz_max: Option<u32>,
    /// The CPU is busy but even its fastest core runs below 90 % of the full
    /// clock (held down by the hardware, the firmware or the power supply).
    pub throttled: bool,
    /// Whole-machine CPU use since the last sample, 0-100 %.
    pub cpu_pct: Option<f64>,
    /// CPU package and GPU temperature, and the CPU's critical limit (°C).
    pub cpu_temp_c: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub temp_crit_c: Option<f64>,
    /// Measured CPU power in W, only where the hardware reports it
    /// (`power_source`: `hwmon` or `rapl`).
    pub power_w: Option<f64>,
    pub power_source: Option<&'static str>,
    /// The CPU's power limit (TDP) in W, where known.
    pub power_cap_w: Option<f64>,
    pub mem_total_mb: Option<u64>,
    pub mem_used_mb: Option<u64>,
    pub swap_used_mb: Option<u64>,
    /// Pressure stall `some avg10` (%): share of time tasks waited for the
    /// CPU, memory or disk.
    pub psi_cpu: Option<f64>,
    pub psi_mem: Option<f64>,
    pub psi_io: Option<f64>,
    pub load5: Option<f64>,
    pub load15: Option<f64>,
    /// CPU use of this process and of its ffmpeg, in % of one core.
    pub station_cpu_pct: Option<f64>,
    pub ffmpeg_cpu_pct: Option<f64>,
    /// Free and total space where the recordings are written.
    pub disk_free_gb: Option<f64>,
    pub disk_total_gb: Option<f64>,
    /// Time since the PC booted.
    pub uptime_s: Option<u64>,
}

/// Busy enough that a low clock means throttling, not idling.
const BUSY_CPU_PCT: f64 = 50.0;
const BUSY_PSI: f64 = 10.0;
/// Below this share of the full clock a busy CPU counts as throttled.
const THROTTLED_CLOCK: f64 = 0.9;
/// Kernel clock ticks per second; 100 on every Linux the station runs.
const HZ: f64 = 100.0;

pub struct HostSampler {
    /// `/` normally, a fake tree in tests.
    root: PathBuf,
    disk: PathBuf,
    pid: u32,
    cpu_model: Option<String>,
    last_cpu: Option<(u64, u64)>,
    last_rapl: Option<(u64, Instant)>,
    last_procs: HashMap<u32, (u64, Instant)>,
}

impl HostSampler {
    /// `disk`: the directory whose file system is reported (recordings).
    pub fn new(disk: PathBuf) -> Self {
        Self::with_root(PathBuf::from("/"), disk, std::process::id())
    }

    fn with_root(root: PathBuf, disk: PathBuf, pid: u32) -> Self {
        let cpu_model = read(&root.join("proc/cpuinfo")).and_then(|t| cpu_model(&t));
        Self {
            root,
            disk,
            pid,
            cpu_model,
            last_cpu: None,
            last_rapl: None,
            last_procs: HashMap::new(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    pub fn sample(&mut self) -> Host {
        let mut h = Host {
            cpu_model: self.cpu_model.clone(),
            ..Host::default()
        };

        // CPU use (deltas of /proc/stat).
        if let Some(now) = read(&self.path("proc/stat")).and_then(|t| cpu_jiffies(&t)) {
            if let Some(prev) = self.last_cpu {
                h.cpu_pct = busy_pct(prev, now);
            }
            self.last_cpu = Some(now);
        }

        // Measured clock per core.
        let cpus = cpu_dirs(&self.path("sys/devices/system/cpu"));
        h.cores = if cpus.is_empty() {
            std::thread::available_parallelism().map_or(1, |n| n.get())
        } else {
            cpus.len()
        };
        for dir in &cpus {
            if let Some(khz) = read_num::<u64>(&dir.join("cpufreq/scaling_cur_freq")) {
                h.cpu_mhz.push((khz / 1000) as u32);
            }
            if let Some(khz) = read_num::<u64>(&dir.join("cpufreq/cpuinfo_max_freq")) {
                let mhz = (khz / 1000) as u32;
                h.cpu_mhz_max = Some(h.cpu_mhz_max.map_or(mhz, |m| m.max(mhz)));
            }
        }

        // Temperatures and power from hwmon.
        let hw = hwmon(&self.path("sys/class/hwmon"));
        h.cpu_temp_c = pick(&hw, CPU_SENSORS, |s| s.temp_c);
        h.temp_crit_c = pick(&hw, CPU_SENSORS, |s| s.crit_c);
        h.gpu_temp_c = pick(&hw, GPU_SENSORS, |s| s.temp_c);
        if h.cpu_temp_c.is_none() {
            h.cpu_temp_c = max_thermal_zone(&self.path("sys/class/thermal"));
        }
        let cpu_power = hw
            .iter()
            .filter(|s| !GPU_SENSORS.contains(&s.name.as_str()));
        h.power_cap_w = cpu_power.clone().find_map(|s| s.power_cap_w);
        if let Some(w) = cpu_power.clone().find_map(|s| s.power_w) {
            h.power_w = Some(round1(w));
            h.power_source = Some("hwmon");
        } else if let Some(w) = self.rapl_watts() {
            h.power_w = Some(round1(w));
            h.power_source = Some("rapl");
        }

        // Memory, pressure, load, uptime.
        if let Some(m) = read(&self.path("proc/meminfo")) {
            let kb = |k| meminfo_kb(&m, k);
            let total = kb("MemTotal:");
            h.mem_total_mb = total.map(|t| t / 1024);
            h.mem_used_mb = total
                .zip(kb("MemAvailable:"))
                .map(|(t, a)| t.saturating_sub(a) / 1024);
            h.swap_used_mb = kb("SwapTotal:")
                .zip(kb("SwapFree:"))
                .map(|(t, f)| t.saturating_sub(f) / 1024);
        }
        h.psi_cpu = read(&self.path("proc/pressure/cpu")).and_then(|t| pressure(&t));
        h.psi_mem = read(&self.path("proc/pressure/memory")).and_then(|t| pressure(&t));
        h.psi_io = read(&self.path("proc/pressure/io")).and_then(|t| pressure(&t));
        if let Some(l) = read(&self.path("proc/loadavg")) {
            let mut it = l.split_whitespace().skip(1).map(|v| v.parse::<f64>().ok());
            h.load5 = it.next().flatten();
            h.load15 = it.next().flatten();
        }
        h.uptime_s = read(&self.path("proc/uptime"))
            .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
            .map(|s| s as u64);

        // CPU share of this process and of its ffmpeg children.
        let (own, ffmpeg) = self.process_cpu();
        h.station_cpu_pct = own;
        h.ffmpeg_cpu_pct = ffmpeg;

        if let Some((free, total)) = disk_space(&self.disk) {
            h.disk_free_gb = Some(round1(free as f64 / GB));
            h.disk_total_gb = Some(round1(total as f64 / GB));
        }

        h.throttled = throttled(&h);
        h.cpu_pct = h.cpu_pct.map(round1);
        h
    }

    /// Package power from the RAPL energy counter, where it is readable
    /// (root-only on most kernels, so usually `None`).
    fn rapl_watts(&mut self) -> Option<f64> {
        let dir = self.path("sys/class/powercap/intel-rapl:0");
        let uj: u64 = read_num(&dir.join("energy_uj"))?;
        let now = Instant::now();
        let prev = self.last_rapl.replace((uj, now))?;
        let secs = now.duration_since(prev.1).as_secs_f64();
        let range: u64 = read_num(&dir.join("max_energy_range_uj")).unwrap_or(u64::MAX);
        let delta = if uj >= prev.0 {
            uj - prev.0
        } else {
            range - prev.0 + uj
        };
        (secs > 0.5).then(|| delta as f64 / 1e6 / secs)
    }

    /// (% of one core for this process, summed % for its ffmpeg children).
    fn process_cpu(&mut self) -> (Option<f64>, Option<f64>) {
        let now = Instant::now();
        let mut seen = HashMap::new();
        let mut own = None;
        let mut ffmpeg: Option<f64> = None;
        let rate = |pid: u32, jiffies: u64, seen: &mut HashMap<u32, (u64, Instant)>| {
            seen.insert(pid, (jiffies, now));
            let (j0, t0) = self.last_procs.get(&pid)?;
            let secs = now.duration_since(*t0).as_secs_f64();
            (secs > 0.0 && jiffies >= *j0).then(|| (jiffies - j0) as f64 / HZ / secs * 100.0)
        };
        if let Some(stat) =
            read(&self.path(&format!("proc/{}/stat", self.pid))).and_then(|t| proc_stat(&t))
        {
            own = rate(self.pid, stat.jiffies, &mut seen);
        }
        if let Ok(entries) = std::fs::read_dir(self.path("proc")) {
            for e in entries.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                    continue;
                };
                let Some(stat) = read(&e.path().join("stat")).and_then(|t| proc_stat(&t)) else {
                    continue;
                };
                if stat.ppid == self.pid && stat.comm == "ffmpeg" {
                    let r = rate(pid, stat.jiffies, &mut seen);
                    // A child seen for the first time counts as running (0 %).
                    ffmpeg = Some(ffmpeg.unwrap_or(0.0) + r.unwrap_or(0.0));
                }
            }
        }
        self.last_procs = seen;
        (own.map(round1), ffmpeg.map(round1))
    }
}

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// hwmon driver names of CPU sensors, best first.
const CPU_SENSORS: &[&str] = &["k10temp", "zenpower", "coretemp", "cpu_thermal", "acpitz"];
const GPU_SENSORS: &[&str] = &["amdgpu", "radeon", "nouveau"];

#[derive(Debug, Default)]
struct Sensor {
    name: String,
    temp_c: Option<f64>,
    crit_c: Option<f64>,
    power_w: Option<f64>,
    power_cap_w: Option<f64>,
}

fn hwmon(dir: &Path) -> Vec<Sensor> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|p| {
            let name = read(&p.join("name"))?.trim().to_owned();
            let milli = |f: &str| read_num::<f64>(&p.join(f)).map(|v| v / 1000.0);
            let micro = |f: &str| read_num::<f64>(&p.join(f)).map(|v| v / 1e6);
            Some(Sensor {
                temp_c: milli("temp1_input")
                    .filter(|c| *c > -40.0 && *c < 150.0)
                    .map(round1),
                crit_c: milli("temp1_crit").map(round1),
                power_w: micro("power1_input").or_else(|| micro("power1_average")),
                power_cap_w: micro("power1_crit")
                    .or_else(|| micro("power1_cap"))
                    .map(round1),
                name,
            })
        })
        .collect()
}

/// The first value of the sensors named in `order`, in that order.
fn pick(sensors: &[Sensor], order: &[&str], get: impl Fn(&Sensor) -> Option<f64>) -> Option<f64> {
    order
        .iter()
        .find_map(|n| sensors.iter().filter(|s| s.name == *n).find_map(&get))
}

fn max_thermal_zone(dir: &Path) -> Option<f64> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("thermal_zone"))
        .filter_map(|e| read_num::<f64>(&e.path().join("temp")))
        .map(|m| m / 1000.0)
        .filter(|c| *c > 0.0 && *c < 150.0)
        .reduce(f64::max)
        .map(round1)
}

/// `cpu0`, `cpu1`, … sorted by number.
fn cpu_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut cpus: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.strip_prefix("cpu")?.parse().ok()?;
            Some((n, e.path()))
        })
        .collect();
    cpus.sort();
    cpus.into_iter().map(|(_, p)| p).collect()
}

/// Busy, and even the fastest core measured below [`THROTTLED_CLOCK`] of
/// the maximum (a hardware throttle holds all cores down; one core resting
/// at a low clock is just saving power, as is an idle CPU).
fn throttled(h: &Host) -> bool {
    let busy =
        h.cpu_pct.is_some_and(|p| p >= BUSY_CPU_PCT) || h.psi_cpu.is_some_and(|p| p >= BUSY_PSI);
    match (h.cpu_mhz_max, h.cpu_mhz.iter().max()) {
        (Some(max), Some(&fastest)) => busy && (fastest as f64) < max as f64 * THROTTLED_CLOCK,
        _ => false,
    }
}

fn cpu_model(cpuinfo: &str) -> Option<String> {
    cpuinfo
        .lines()
        .find(|l| l.starts_with("model name"))?
        .split_once(':')
        .map(|(_, v)| v.trim().to_owned())
}

/// `(busy, total)` jiffies from the `cpu` line of `/proc/stat`.
fn cpu_jiffies(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse().ok())
        .collect();
    if v.len() < 5 {
        return None;
    }
    let total: u64 = v.iter().take(8).sum();
    let idle = v[3] + v[4]; // idle + iowait
    Some((total.saturating_sub(idle), total))
}

fn busy_pct(prev: (u64, u64), now: (u64, u64)) -> Option<f64> {
    let total = now.1.checked_sub(prev.1)?;
    let busy = now.0.checked_sub(prev.0)?;
    (total > 0).then(|| 100.0 * busy as f64 / total as f64)
}

/// `some avg10=…` from a `/proc/pressure/*` file.
fn pressure(text: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with("some"))?
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("avg10="))?
        .parse()
        .ok()
}

fn meminfo_kb(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find(|l| l.starts_with(key))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

struct ProcStat {
    comm: String,
    ppid: u32,
    /// utime + stime.
    jiffies: u64,
}

/// `/proc/<pid>/stat`; the command name in field 2 may contain spaces and
/// parentheses, so the rest is split after the last `)`.
fn proc_stat(text: &str) -> Option<ProcStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let comm = text.get(open + 1..close)?.to_owned();
    let f: Vec<&str> = text.get(close + 2..)?.split_whitespace().collect();
    Some(ProcStat {
        comm,
        ppid: f.get(1)?.parse().ok()?,
        jiffies: f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `s` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let frsize = s.f_frsize as u64;
    Some((s.f_bavail as u64 * frsize, s.f_blocks as u64 * frsize))
}

#[cfg(not(target_os = "linux"))]
fn disk_space(_dir: &Path) -> Option<(u64, u64)> {
    None
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn read_num<T: std::str::FromStr>(path: &Path) -> Option<T> {
    read(path)?.trim().parse().ok()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parsers() {
        assert_eq!(
            cpu_jiffies("cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1"),
            Some((150, 1000))
        );
        assert_eq!(busy_pct((150, 1000), (250, 1200)), Some(50.0));
        assert_eq!(
            pressure("some avg10=43.72 avg60=39.13 avg300=37.40 total=1\nfull avg10=0.00"),
            Some(43.72)
        );
        assert_eq!(
            meminfo_kb(
                "MemTotal:  3426304 kB\nMemAvailable: 2333184 kB",
                "MemAvailable:"
            ),
            Some(2333184)
        );
        assert_eq!(
            cpu_model(
                "processor\t: 0\nmodel name\t: AMD GX-415GA SOC with Radeon(tm) HD Graphics\n"
            ),
            Some("AMD GX-415GA SOC with Radeon(tm) HD Graphics".into())
        );
        let s = proc_stat("123 (ffmpeg (x) y) S 77 2 3 4 5 6 7 8 9 10 250 50 0 0").unwrap();
        assert_eq!(
            (s.comm.as_str(), s.ppid, s.jiffies),
            ("ffmpeg (x) y", 77, 300)
        );
    }

    #[test]
    fn throttled_only_when_busy_and_slow() {
        let mut h = Host {
            cpu_pct: Some(90.0),
            cpu_mhz: vec![798; 4],
            cpu_mhz_max: Some(1500),
            ..Host::default()
        };
        assert!(throttled(&h));
        h.cpu_pct = Some(10.0);
        assert!(
            !throttled(&h),
            "an idle CPU at a low clock is just saving power"
        );
        h.psi_cpu = Some(40.0);
        assert!(throttled(&h), "busy by CPU pressure");
        h.cpu_mhz = vec![1497; 4];
        assert!(!throttled(&h));
        h.cpu_mhz = vec![1497, 1497, 1497, 798];
        assert!(!throttled(&h), "one slow core is not a throttled CPU");
        h.cpu_mhz_max = None;
        assert!(!throttled(&h), "no maximum, no verdict");
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    /// A GX-415GA station as seen on the event PCs: four cores held at
    /// 800 MHz, k10temp + radeon, fam15h_power with only the TDP.
    #[test]
    fn fake_station_tree() {
        let root = std::env::temp_dir().join(format!("nestris-hostinfo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        write(&root, "proc/cpuinfo", "model name\t: AMD GX-415GA SOC\n");
        write(&root, "proc/stat", "cpu  100 0 0 900 0 0 0 0\n");
        for c in 0..4 {
            let d = format!("sys/devices/system/cpu/cpu{c}/cpufreq");
            write(&root, &format!("{d}/scaling_cur_freq"), "798486\n");
            write(&root, &format!("{d}/cpuinfo_max_freq"), "1500000\n");
            // What station 4 showed: the kernel asked for full clock all
            // the time, the hardware ran at 800 MHz. Must not fool us.
            write(
                &root,
                &format!("{d}/stats/time_in_state"),
                "1500000 1000\n800000 0\n",
            );
        }
        write(&root, "sys/class/hwmon/hwmon0/name", "acpitz\n");
        write(&root, "sys/class/hwmon/hwmon0/temp1_input", "40000\n");
        write(&root, "sys/class/hwmon/hwmon1/name", "radeon\n");
        write(&root, "sys/class/hwmon/hwmon1/temp1_input", "48000\n");
        write(&root, "sys/class/hwmon/hwmon2/name", "fam15h_power\n");
        write(&root, "sys/class/hwmon/hwmon2/power1_crit", "14995117\n");
        write(&root, "sys/class/hwmon/hwmon3/name", "k10temp\n");
        write(&root, "sys/class/hwmon/hwmon3/temp1_input", "47250\n");
        write(&root, "sys/class/hwmon/hwmon3/temp1_crit", "70000\n");
        write(
            &root,
            "proc/meminfo",
            "MemTotal: 3436544 kB\nMemAvailable: 2433024 kB\nSwapTotal: 1048572 kB\nSwapFree: 1048572 kB\n",
        );
        write(
            &root,
            "proc/pressure/cpu",
            "some avg10=43.72 avg60=39.13 avg300=37.40 total=1\n",
        );
        write(&root, "proc/loadavg", "7.72 7.18 7.22 3/300 1234\n");
        write(&root, "proc/uptime", "9213.55 30000.00\n");
        write(
            &root,
            "proc/4242/stat",
            "4242 (nestris-station) S 1 0 0 0 0 0 0 0 0 0 1000 200 0 0\n",
        );
        write(
            &root,
            "proc/4300/stat",
            "4300 (ffmpeg) S 4242 0 0 0 0 0 0 0 0 0 500 100 0 0\n",
        );
        write(
            &root,
            "proc/4301/stat",
            "4301 (bash) S 4242 0 0 0 0 0 0 0 0 0 9 9 0 0\n",
        );

        let mut s = HostSampler::with_root(root.clone(), root.clone(), 4242);
        let first = s.sample();
        assert_eq!(first.cpu_model.as_deref(), Some("AMD GX-415GA SOC"));
        assert_eq!(first.cores, 4);
        assert_eq!(first.cpu_mhz, vec![798; 4]);
        assert_eq!(first.cpu_mhz_max, Some(1500));
        assert_eq!(first.cpu_pct, None, "no delta on the first sample");
        assert_eq!(first.cpu_temp_c, Some(47.3));
        assert_eq!(first.temp_crit_c, Some(70.0));
        assert_eq!(first.gpu_temp_c, Some(48.0));
        assert_eq!((first.power_w, first.power_source), (None, None));
        assert_eq!(first.power_cap_w, Some(15.0));
        assert_eq!(
            (first.mem_total_mb, first.mem_used_mb, first.swap_used_mb),
            (Some(3356), Some(980), Some(0))
        );
        assert_eq!(first.psi_cpu, Some(43.72));
        assert_eq!((first.load5, first.load15), (Some(7.18), Some(7.22)));
        assert_eq!(first.uptime_s, Some(9213));
        assert_eq!(
            first.ffmpeg_cpu_pct,
            Some(0.0),
            "a new child counts as running"
        );
        // Busy (PSI) and already below 90 % of the full clock.
        assert!(first.throttled);

        // Second sample: 90 % busy, still 800 MHz -> throttled; then back
        // at full clock -> not.
        write(&root, "proc/stat", "cpu  1000 0 0 1000 0 0 0 0\n");
        let second = s.sample();
        assert_eq!(second.cpu_pct, Some(90.0));
        assert!(second.throttled);
        assert!(second.station_cpu_pct.is_some());
        for c in 0..4 {
            write(
                &root,
                &format!("sys/devices/system/cpu/cpu{c}/cpufreq/scaling_cur_freq"),
                "1497159\n",
            );
        }
        assert!(!s.sample().throttled);
        fs::remove_dir_all(&root).unwrap();
    }
}
