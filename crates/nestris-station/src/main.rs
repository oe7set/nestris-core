//! `nestris-station`: the headless tournament station daemon.
//!
//! Captures the NES picture from a USB capture device, runs the recognition
//! engine, attributes games to the player on the RFID reader, detects the
//! Select score cheat, validates every result and publishes everything to
//! the host over MQTT. Built to run unattended under systemd: every
//! component reconnects on its own, and the watchdog restarts the process
//! if the main loop ever wedges. See `docs/STATION.md`.

mod bench;
mod config;
mod health;
mod hostinfo;
mod mqtt;
mod payload;
mod remote;
mod rfid;
mod session;
mod spool;
mod telemetry;
mod update;
mod upload;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use nestris_engine::enums::GameState;
use nestris_engine::output::OutputFrame;
use nestris_engine::processor::FrameProcessor;
use nestris_host::capture_ffmpeg;
use nestris_host::capture_supervisor::{
    CaptureMsg, CaptureStats, CaptureStatus, CaptureSupervisor, Recv,
};
use nestris_host::recalib_thread::RecalibThread;
use nestris_host::recording::RecordingSink;
use nestris_ngf::recorder::{GameRecorder, RecorderConfig, RecorderEvent};
use tracing::{error, info, warn};

use crate::config::{DEFAULT_CONFIG, LoadedConfig, StationConfig};
use crate::health::Watchdog;
use crate::mqtt::{MqttLink, topic};
use crate::payload::{ConfigReport, Devices, PlayerPayload, Status};
use crate::remote::{RemoteDoc, RemoteStatus};
use crate::rfid::{RfidReader, RfidSnapshot};
use crate::session::{SessionEvent, SessionTracker, game_state_str};
use crate::spool::Spool;
use crate::telemetry::Telemetry;
use crate::update::{Msg as UpdateMsg, Request as UpdateRequest, Target as UpdateTarget};
use crate::upload::{UploadJob, UploadQueue, Uploader, UploaderConfig};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
const STATUS_MIN_GAP: Duration = Duration::from_millis(500);
/// Commands from `<base>/cmd` that are forwarded to the RFID reader
/// (protocol v2, `nestris-rfid-reader/docs/PROTOCOL.md`): text on its display,
/// writing a card, its display settings. `reboot`/`hello` stay with the station.
const READER_COMMANDS: [&str; 3] = ["show", "write", "config"];
/// After flashing, the reader must say hello with the new firmware within this.
const READER_HELLO_AFTER_FLASH: Duration = Duration::from_secs(25);

#[derive(Parser)]
#[command(
    name = "nestris-station",
    version,
    about = "Headless NES-Tetris tournament station"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(clap::Args)]
struct ConfigArgs {
    /// Station config file (.toml/.json/.yaml).
    #[arg(long, short, default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    /// Override a config field, e.g. `--set mqtt.host=10.0.0.5`. Repeatable;
    /// applied after the file and `NESTRIS_STATION__*` environment variables.
    #[arg(long = "set", value_name = "PATH=VALUE")]
    set: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the station (the systemd service command).
    Run {
        #[command(flatten)]
        cfg: ConfigArgs,
        /// Feed a recorded .ngf/.ngf.gz game instead of the capture device
        /// (end-to-end test of sessions, cheat detection and MQTT).
        #[arg(long)]
        replay: Option<PathBuf>,
        /// Replay as fast as possible instead of at recorded speed.
        #[arg(long)]
        fast: bool,
    },
    /// Validate the configuration and print it resolved (secrets masked).
    CheckConfig {
        #[command(flatten)]
        cfg: ConfigArgs,
    },
    /// List capture devices and serial ports.
    ListDevices,
    /// Measure the capture + engine pipeline on this machine (no MQTT):
    /// a video file paced at its real rate, or the configured device (stop
    /// the service first).
    Bench {
        #[command(flatten)]
        cfg: ConfigArgs,
        /// Video file to feed instead of `capture.device`.
        #[arg(long)]
        input: Option<PathBuf>,
        /// Real frame rate of a file muxed with a wrong one (e.g. `50` for
        /// the MS2109 captures stored as 25 fps).
        #[arg(long)]
        fps: Option<f64>,
        /// Start position in the file, seconds.
        #[arg(long, default_value_t = 0.0)]
        start: f64,
        /// Measure this long, seconds.
        #[arg(long, default_value_t = 60.0)]
        seconds: f64,
        /// Print the summary as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Connect to the broker, publish a test status and report.
    TestMqtt {
        #[command(flatten)]
        cfg: ConfigArgs,
    },
    /// Check a downloaded update (used by the root helper): the release
    /// signature of `<dir>/SHA256SUMS.txt` and the checksum of `<dir>/<file>`.
    VerifyUpdate { dir: PathBuf, file: String },
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Cmd::Run { cfg, replay, fast } => {
            load_full(&cfg).and_then(|loaded| run(loaded, ConfigSource::of(&cfg), replay, fast))
        }
        Cmd::CheckConfig { cfg } => load_full(&cfg).and_then(|loaded| {
            let c = loaded.cfg;
            println!("{}", serde_json::to_string_pretty(&c.masked())?);
            match loaded.remote.state {
                "none" => {}
                "rejected" => eprintln!(
                    "remote config rev {:?} REJECTED and set aside: {}",
                    loaded.remote.rev,
                    loaded.remote.error.as_deref().unwrap_or("")
                ),
                _ => eprintln!(
                    "remote config rev {:?} from NestrisLTM: {}",
                    loaded.remote.rev, loaded.remote.values
                ),
            }
            c.mqtt_password().context("mqtt.password_file")?;
            eprintln!(
                "config OK: capture {}, topics {}/#, state dir {}",
                c.capture_input(),
                c.topic_base(),
                c.state_dir().display()
            );
            Ok(())
        }),
        Cmd::ListDevices => {
            list_devices();
            Ok(())
        }
        Cmd::TestMqtt { cfg } => load(&cfg).and_then(test_mqtt),
        Cmd::Bench {
            mut cfg,
            input,
            fps,
            start,
            seconds,
            json,
        } => {
            // No broker or reader is involved; the file replaces the device.
            let mut sets = vec![
                "mqtt.host=bench".to_string(),
                "rfid.enabled=false".to_string(),
            ];
            if let Some(input) = &input {
                sets.push(format!("capture.device=file:{}", input.display()));
            }
            sets.append(&mut cfg.set);
            cfg.set = sets;
            let args = bench::BenchArgs {
                fps,
                start,
                seconds,
                json,
            };
            load(&cfg).and_then(|c| bench::run(c, &args, &AtomicBool::new(false)))
        }
        Cmd::VerifyUpdate { dir, file } => update::verify_files(&dir, &file).map(|()| {
            println!("{file}: signature and checksum OK");
        }),
    };
    if let Err(e) = result {
        error!("{e:#}");
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

/// Where the configuration came from: needed again to check remote sets.
#[derive(Clone, Debug)]
struct ConfigSource {
    path: Option<PathBuf>,
    set: Vec<String>,
}

impl ConfigSource {
    fn of(args: &ConfigArgs) -> Self {
        Self {
            path: args.config.exists().then(|| args.config.clone()),
            set: args.set.clone(),
        }
    }
}

fn load(args: &ConfigArgs) -> Result<StationConfig> {
    load_full(args).map(|loaded| loaded.cfg)
}

/// The configuration with the remote layer set from NestrisLTM.
fn load_full(args: &ConfigArgs) -> Result<LoadedConfig> {
    let path = args.config.exists().then_some(args.config.as_path());
    if path.is_none() && args.config != Path::new(DEFAULT_CONFIG) {
        bail!("config file {} not found", args.config.display());
    }
    let loaded = StationConfig::load_full(path, &args.set)?;
    init_logging(&loaded.cfg.log.level);
    if loaded.remote.state == "rejected" {
        warn!(
            rev = ?loaded.remote.rev,
            error = loaded.remote.error.as_deref().unwrap_or(""),
            "remote config rejected, running on the local config"
        );
    }
    Ok(loaded)
}

fn init_logging(level: &str) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(level))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    // journald stamps every line itself.
    let under_systemd = std::env::var_os("JOURNAL_STREAM").is_some();
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(!under_systemd);
    let _ = if under_systemd {
        builder.without_time().try_init()
    } else {
        builder.try_init()
    };
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        error!("panic: {info}");
        default_hook(info);
    }));
}

/// Capture devices with their formats, and serial ports (Linux).
fn scan_devices() -> Devices {
    let capture = capture_ffmpeg::list_v4l2_devices()
        .into_iter()
        .map(|path| {
            let formats = capture_ffmpeg::v4l2_formats_text(&path)
                .map(|text| remote::parse_v4l2_formats(&text))
                .unwrap_or_default();
            remote::CaptureDevice {
                path: path.display().to_string(),
                formats,
            }
        })
        .collect();
    let mut serial: Vec<String> = std::fs::read_dir("/dev/serial/by-id")
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path().display().to_string())
                .collect()
        })
        .unwrap_or_default();
    serial.sort();
    Devices { capture, serial }
}

fn list_devices() {
    if cfg!(windows) {
        match capture_ffmpeg::list_devices() {
            Ok(raw) => print!("{raw}"),
            Err(e) => eprintln!("{e:#}"),
        }
    } else {
        println!("capture devices (capture.device):");
        for device in capture_ffmpeg::list_v4l2_devices() {
            println!("  {}", device.display());
        }
        println!("serial ports (rfid.port):");
        for dir in ["/dev/serial/by-id"] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                let mut ports: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                ports.sort();
                for port in ports {
                    println!("  {}", port.display());
                }
            }
        }
    }
}

fn test_mqtt(cfg: StationConfig) -> Result<()> {
    let spool = Arc::new(Spool::open(
        std::env::temp_dir().join("nestris-station-test-spool"),
        10,
    )?);
    let link = MqttLink::start(&cfg, spool)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !link.connected() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    if !link.connected() {
        link.shutdown(&cfg.station.id);
        bail!(
            "no connection to {}:{} within 10 s (see the log above)",
            cfg.mqtt.host,
            cfg.mqtt.port
        );
    }
    link.publish_live(
        "test",
        &serde_json::json!({"station": cfg.station.id, "ts": payload::now()}).to_string(),
    );
    std::thread::sleep(Duration::from_millis(500));
    println!(
        "connected to {}:{}; published {}",
        cfg.mqtt.host,
        cfg.mqtt.port,
        link.topic("test")
    );
    link.shutdown(&cfg.station.id);
    Ok(())
}

/// Shutdown request flag (SIGTERM/SIGINT/SIGHUP on Unix).
fn shutdown_flag() -> Result<Arc<AtomicBool>> {
    let term = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    for sig in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(sig, term.clone())?;
    }
    Ok(term)
}

fn run(
    loaded: LoadedConfig,
    source: ConfigSource,
    replay: Option<PathBuf>,
    fast: bool,
) -> Result<()> {
    let LoadedConfig {
        cfg,
        remote,
        locked,
    } = loaded;
    info!(station = %cfg.station.id, version = VERSION, remote = remote.state, rev = ?remote.rev, "starting");
    let term = shutdown_flag()?;
    let spool = Arc::new(Spool::open(cfg.spool_dir(), cfg.spool.max_files)?);
    let pending = spool.list().len();
    info!(dir = %spool.dir().display(), pending, "message spool ready");
    let mut station = Station::new(cfg, spool)?;
    station.remote = RemoteConfig {
        source,
        status: remote,
        locked,
        devices: None,
        dirty: true,
        restart_after_game: false,
    };
    let mut watchdog = Watchdog::new();
    watchdog.ready();

    let result = match replay {
        Some(file) => station.run_replay(&file, fast, &term, &mut watchdog),
        None => station.run_capture(&term, &mut watchdog),
    };
    watchdog.stopping();
    station.shutdown();
    result
}

/// Extra demo fingerprints for other ROMs (`nestris demo learn` output).
const DEMO_FINGERPRINT_DIR: &str = "/etc/nestris-station/demo";
/// Demo recordings kept with `session.demo.keep_recordings`.
const DEMO_RECORDINGS_KEPT: usize = 20;

/// The built-in demo fingerprints plus every `*.json` in `dir`.
fn demo_fingerprints(dir: &Path) -> Vec<nestris_engine::integrity::demo::Fingerprint> {
    use nestris_engine::integrity::demo::{builtin_fingerprints, parse_fingerprints};
    let mut fps = builtin_fingerprints();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return fps;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    for path in paths {
        match std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|t| parse_fingerprints(&t).map_err(anyhow::Error::from))
        {
            Ok(more) => {
                info!(path = %path.display(), count = more.len(), "demo fingerprints loaded");
                for fp in more {
                    fps.retain(|f| f.id != fp.id);
                    fps.push(fp);
                }
            }
            Err(e) => warn!(path = %path.display(), error = %format!("{e:#}"),
                            "ignoring a broken demo fingerprint file"),
        }
    }
    fps
}

/// Keep the `keep` newest files in `dir`.
fn prune_newest(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
}

struct Station {
    cfg: StationConfig,
    mqtt: Option<MqttLink>,
    rfid: Option<RfidReader>,
    session: SessionTracker,
    recording: Option<(GameRecorder, RecordingSink)>,
    /// Upload queue for finished recordings (None when host.url is empty).
    uploads: Option<Arc<UploadQueue>>,
    uploader: Option<Uploader>,
    /// Game id of the session game that belongs to the running recording.
    recording_game: Option<String>,
    /// The running (or just finished) recording shows an attract-mode demo.
    recording_demo: bool,
    last_game: Option<String>,
    /// Attract-mode demos skipped since the start, and when the last ended.
    demos_skipped: u64,
    last_demo_at: Option<String>,
    started: Instant,
    capture: &'static str,
    capture_detail: Option<String>,
    lock: String,
    game_state: GameState,
    last_status_key: Option<String>,
    last_status_at: Instant,
    last_player: Option<(bool, Option<rfid::Player>, bool)>,
    live_interval: Duration,
    last_live_at: Instant,
    last_live_key: String,
    telemetry: Telemetry,
    /// Readings of the PC for `status.host` (Linux only).
    host: Option<hostinfo::HostSampler>,
    dropped_frames: u64,
    /// Sequence number of the next `live` message (gaps = lost messages).
    live_seq: u64,
    last_prune: Option<Instant>,
    update: Option<UpdateRun>,
    remote: RemoteConfig,
    /// Leave the main loop for a restart (systemd starts us again).
    exit_for_restart: bool,
}

/// The remote configuration as this process knows it (`remote.rs`).
struct RemoteConfig {
    source: ConfigSource,
    status: RemoteStatus,
    locked: Vec<String>,
    devices: Option<Devices>,
    /// The `config` topic needs publishing.
    dirty: bool,
    /// A new set is stored; restart once no game runs.
    restart_after_game: bool,
}

/// An update started from NestrisLTM (`update.rs`).
struct UpdateRun {
    req: UpdateRequest,
    rx: Receiver<UpdateMsg>,
    tx: Sender<UpdateMsg>,
    /// Flashed: waiting for the reader's hello with the new firmware.
    waiting_since: Option<Instant>,
}

impl Station {
    fn new(cfg: StationConfig, spool: Arc<Spool>) -> Result<Station> {
        let mqtt = MqttLink::start(&cfg, spool)?;
        let rfid = cfg
            .rfid
            .enabled
            .then(|| RfidReader::start(cfg.rfid.clone()));
        let recording = if cfg.recording.enabled {
            let dir = cfg.recording_dir();
            let sink = RecordingSink::new(dir.clone(), cfg.recording.gzip)?;
            info!(dir = %dir.display(), "recording games");
            // record_partial: a game the station joined mid-way (restart,
            // replay) is still recorded; the session flags it as partial_game.
            let recorder = GameRecorder::new(RecorderConfig {
                record_partial: true,
                ..RecorderConfig::default()
            });
            Some((recorder, sink))
        } else {
            None
        };
        let (uploads, uploader) = if cfg.recording.enabled && !cfg.host.url.is_empty() {
            let token = cfg
                .host_token()?
                .context("host.url is set but host.token / host.token_file is empty")?;
            let queue = Arc::new(UploadQueue::open(cfg.uploads_dir())?);
            let uploader = Uploader::start(
                queue.clone(),
                UploaderConfig {
                    base_url: cfg.host.url.clone(),
                    station: cfg.station.id.clone(),
                    token,
                    retry_max: Duration::from_secs_f64(cfg.host.retry_max_s.max(5.0)),
                    max_age: Duration::from_secs_f64(cfg.host.max_age_h.max(1.0) * 3600.0),
                    timeout: Duration::from_secs_f64(cfg.host.timeout_s.max(5.0)),
                },
            );
            info!(host = %cfg.host.url, "uploading recordings to the host");
            (Some(queue), Some(uploader))
        } else {
            (None, None)
        };
        let mut session = SessionTracker::new(
            cfg.session.clone(),
            cfg.integrity.clone(),
            cfg.station.id.clone(),
            Duration::from_secs_f64(cfg.rfid.player_grace_s.max(0.0)),
        );
        let fingerprints = demo_fingerprints(Path::new(DEMO_FINGERPRINT_DIR));
        info!(
            enabled = cfg.session.demo.enabled,
            fingerprints = fingerprints.len(),
            "attract-mode demo detection"
        );
        session.set_fingerprints(fingerprints);
        let live_interval = Duration::from_secs_f64(1.0 / cfg.mqtt.live_max_hz);
        let telemetry = Telemetry::new((cfg.capture.fps > 0.0).then_some(cfg.capture.fps));
        let host =
            cfg!(target_os = "linux").then(|| hostinfo::HostSampler::new(cfg.recording_dir()));
        Ok(Station {
            cfg,
            mqtt: Some(mqtt),
            rfid,
            session,
            recording,
            uploads,
            uploader,
            recording_game: None,
            recording_demo: false,
            last_game: None,
            demos_skipped: 0,
            last_demo_at: None,
            started: Instant::now(),
            capture: "opening",
            capture_detail: None,
            lock: "unlocked".into(),
            game_state: GameState::Unknown,
            last_status_key: None,
            last_status_at: Instant::now(),
            last_player: None,
            live_interval,
            last_live_at: Instant::now() - live_interval,
            last_live_key: String::new(),
            host,
            telemetry,
            dropped_frames: 0,
            live_seq: 0,
            last_prune: None,
            update: None,
            remote: RemoteConfig {
                source: ConfigSource {
                    path: None,
                    set: Vec::new(),
                },
                status: RemoteStatus::none(),
                locked: Vec::new(),
                devices: None,
                dirty: true,
                restart_after_game: false,
            },
            exit_for_restart: false,
        })
        .inspect(Station::report_helper_result)
    }

    /// After a station update the root helper left a result: report it.
    fn report_helper_result(&self) {
        if let Some((ok, version, detail)) = update::take_result(&self.cfg.updates_dir()) {
            if ok {
                info!(version, "station updated");
            } else {
                error!(version, detail, "station update failed");
            }
            let installed = VERSION.to_string();
            self.publish_update(
                UpdateTarget::Station,
                if ok { &installed } else { &version },
                if ok { "done" } else { "failed" },
                Some(detail),
                None,
            );
        }
    }

    fn publish_update(
        &self,
        target: UpdateTarget,
        version: &str,
        state: &'static str,
        detail: Option<String>,
        progress: Option<f64>,
    ) {
        let event = update::UpdateEvent {
            station: self.cfg.station.id.clone(),
            target,
            version: version.to_string(),
            state,
            detail,
            progress,
            ts: payload::now(),
        };
        if let Ok(json) = serde_json::to_string(&event) {
            self.mqtt().publish_retained(topic::UPDATE, json);
        }
    }

    fn start_update(&mut self, cmd: &serde_json::Value) {
        let req = match UpdateRequest::parse(cmd) {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "update command rejected");
                return;
            }
        };
        let refuse = |why: String| Some(why);
        let refusal = if !self.cfg.update.enabled {
            refuse("updates are disabled (update.enabled)".into())
        } else if self.update.is_some() {
            refuse("an update is already running".into())
        } else if self.session.game_id().is_some() && !req.allow_running {
            refuse("game running".into())
        } else if self.cfg.host.url.is_empty() {
            refuse("host.url is not set (updates come from NestrisLTM)".into())
        } else if req.target == UpdateTarget::Reader && self.cfg.rfid.port.is_empty() {
            refuse("rfid.port is not set".into())
        } else {
            None
        };
        if let Some(why) = refusal {
            warn!(reason = %why, "update refused");
            self.publish_update(req.target, &req.version, "failed", Some(why), None);
            return;
        }
        let token = match self.cfg.host_token() {
            Ok(Some(t)) => t,
            _ => {
                self.publish_update(
                    req.target,
                    &req.version,
                    "failed",
                    Some("host.token is not set".into()),
                    None,
                );
                return;
            }
        };
        info!(target = ?req.target, release = %req.release, version = %req.version, "update started");
        let (tx, rx) = channel();
        update::spawn(
            req.clone(),
            update::HostAccess {
                base_url: self.cfg.host.url.clone(),
                station: self.cfg.station.id.clone(),
                token,
                timeout: Duration::from_secs(300),
            },
            self.cfg.updates_dir(),
            tx.clone(),
        );
        self.publish_update(req.target, &req.version, "downloading", None, None);
        self.update = Some(UpdateRun {
            req,
            rx,
            tx,
            waiting_since: None,
        });
    }

    /// Progress of a running update (called from `tick`).
    fn poll_update(&mut self) {
        let Some(run) = &self.update else {
            return;
        };
        let msgs: Vec<UpdateMsg> = run.rx.try_iter().collect();
        let (target, version) = (run.req.target, run.req.version.clone());
        for msg in msgs {
            match msg {
                UpdateMsg::State {
                    state,
                    detail,
                    progress,
                } => self.publish_update(target, &version, state, detail, progress),
                UpdateMsg::Flash { image, offset } => {
                    // Free the serial port: dropping the reader joins its thread.
                    self.rfid = None;
                    let tx = self.update.as_ref().map(|r| r.tx.clone());
                    if let Some(tx) = tx {
                        info!(port = %self.cfg.rfid.port, offset = format!("{offset:#x}"), "flashing the reader");
                        update::spawn_flash(
                            self.cfg.update.esptool.clone(),
                            self.cfg.rfid.port.clone(),
                            self.cfg.update.flash_baud,
                            image,
                            offset,
                            tx,
                        );
                    }
                    self.publish_update(target, &version, "flashing", None, Some(0.0));
                }
                UpdateMsg::Flashed(result) => {
                    self.rfid = self
                        .cfg
                        .rfid
                        .enabled
                        .then(|| RfidReader::start(self.cfg.rfid.clone()));
                    match result {
                        Ok(()) => {
                            if let Some(run) = self.update.as_mut() {
                                run.waiting_since = Some(Instant::now());
                            }
                            self.publish_update(target, &version, "waiting", None, None);
                        }
                        Err(e) => return self.finish_update(false, e),
                    }
                }
                UpdateMsg::Requested => {
                    // The root helper installs and restarts the station; the
                    // result is reported by the next start.
                    self.publish_update(
                        target,
                        &version,
                        "installing",
                        Some("the station restarts".into()),
                        None,
                    );
                    self.update = None;
                    return;
                }
                UpdateMsg::Failed(e) => return self.finish_update(false, e),
            }
        }
        let waiting = self.update.as_ref().and_then(|r| r.waiting_since);
        if let Some(since) = waiting {
            let fw = self.rfid_snapshot().info.map(|i| i.fw);
            if fw.as_deref() == Some(version.as_str()) {
                self.finish_update(true, format!("reader reports {version}"));
            } else if since.elapsed() > READER_HELLO_AFTER_FLASH {
                let got = fw.unwrap_or_else(|| "nothing".into());
                self.finish_update(
                    false,
                    format!("reader reports {got} after flashing, expected {version}"),
                );
            }
        }
    }

    fn finish_update(&mut self, ok: bool, detail: String) {
        let Some(run) = self.update.take() else {
            return;
        };
        if ok {
            info!(detail, "update done");
        } else {
            error!(detail, "update failed");
        }
        let state = if ok { "done" } else { "failed" };
        self.publish_update(run.req.target, &run.req.version, state, Some(detail), None);
    }

    fn mqtt(&self) -> &MqttLink {
        self.mqtt.as_ref().expect("mqtt link lives until shutdown")
    }

    fn run_capture(&mut self, term: &AtomicBool, watchdog: &mut Watchdog) -> Result<()> {
        let supervisor = CaptureSupervisor::start(self.cfg.supervisor());
        let mut processor = FrameProcessor::new(self.cfg.engine.clone());
        let background = self.cfg.engine.calibration.background_recalibration;
        let mut recalib = background.then(RecalibThread::start);
        let mut down_since: Option<Instant> = Some(Instant::now());
        while !term.load(Ordering::Relaxed) && !self.exit_for_restart {
            match supervisor.recv(Duration::from_millis(200)) {
                Recv::Msg(CaptureMsg::Frame(frame, read_at)) => {
                    if let Some(since) = down_since.take() {
                        self.session.capture_gap(since.elapsed().as_secs_f64());
                    }
                    let t0 = Instant::now();
                    let result = catch_unwind(AssertUnwindSafe(|| processor.process(&frame)));
                    match result {
                        Ok(out) => {
                            if let Some(recalib) = &mut recalib {
                                recalib.drive(&mut processor, &frame);
                            }
                            let engine_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            self.lock = format!("{:?}", processor.lock_state()).to_lowercase();
                            let age = || read_at.elapsed().as_secs_f64() * 1000.0;
                            self.handle_output(&out, Some(&age));
                            let size = (frame.image.width, frame.image.height);
                            self.telemetry
                                .frame(Some(engine_ms), Some(age()), Some(size));
                        }
                        Err(_) => {
                            error!(seq = frame.seq, "engine panicked; rebuilding it");
                            processor = FrameProcessor::new(self.cfg.engine.clone());
                            recalib = background.then(RecalibThread::start);
                            self.session.engine_restart();
                        }
                    }
                }
                Recv::Msg(CaptureMsg::Status(status)) => {
                    let ended = status == CaptureStatus::Ended;
                    self.set_capture(status);
                    if self.capture != "ok" {
                        down_since.get_or_insert_with(Instant::now);
                    }
                    if ended {
                        info!("capture source ended");
                        break;
                    }
                }
                Recv::Timeout => {}
                Recv::Closed => break,
            }
            if let Some(since) = down_since {
                let events = self.session.capture_down_for(since.elapsed().as_secs_f64());
                self.publish_events(events);
            }
            let stats = supervisor.stats();
            self.dropped_frames = stats.dropped;
            self.telemetry.roll(stats);
            self.tick(watchdog);
        }
        supervisor.stop();
        Ok(())
    }

    fn run_replay(
        &mut self,
        file: &Path,
        fast: bool,
        term: &AtomicBool,
        watchdog: &mut Watchdog,
    ) -> Result<()> {
        let replay = nestris_ngf::replay::ReplayFile::load(file)
            .with_context(|| format!("load replay {}", file.display()))?;
        let mut engine = nestris_ngf::replay::ReplayEngine::new(replay);
        info!(file = %file.display(), frames = engine.frame_count(), "replaying");
        self.capture = "ok";
        self.capture_detail = Some(format!("replay {}", file.display()));
        let started = Instant::now();
        for index in 0..engine.frame_count() {
            if term.load(Ordering::Relaxed) {
                break;
            }
            if !fast {
                let due = Duration::from_millis(u64::from(engine.ctime_ms_at(index)));
                if let Some(wait) = due.checked_sub(started.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
            let out = engine.output_at(index);
            self.handle_output(&out, None);
            self.telemetry.frame(None, None, None);
            self.telemetry.roll(CaptureStats {
                delivered: index as u64 + 1,
                ..CaptureStats::default()
            });
            self.tick(watchdog);
        }
        // Let the end-of-game logic see the recording's end: feed game-over
        // frames (a replay stops at the last in-game frame).
        let mut tail = engine.output_at(engine.frame_count().saturating_sub(1));
        tail.game_state = GameState::GameOver;
        tail.events.clear();
        for _ in 0..=self.cfg.session.end_confirm_frames {
            self.handle_output(&tail, None);
        }
        // Give the MQTT link a moment to flush the result.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !term.load(Ordering::Relaxed) && self.mqtt().connected()
        {
            if self.mqtt().pending() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn rfid_snapshot(&self) -> RfidSnapshot {
        self.rfid.as_ref().map(|r| r.snapshot()).unwrap_or_default()
    }

    /// `age_ms`: how long ago the frame was read from the capture.
    fn handle_output(&mut self, out: &OutputFrame, age_ms: Option<&dyn Fn() -> f64>) {
        self.game_state = out.game_state;
        let rfid = self.rfid_snapshot();
        let events = self.session.push(out, &rfid);
        self.note_games(&events);
        self.publish_events(events);

        let mut saved = Vec::new();
        if let Some((recorder, sink)) = &mut self.recording {
            let events = recorder.push(out);
            if events
                .iter()
                .any(|e| matches!(e, RecorderEvent::GameStarted { .. }))
            {
                // A new recording belongs to no session game yet.
                self.recording_game = None;
                self.recording_demo = false;
            }
            match sink.handle(recorder, events) {
                Ok(paths) => saved = paths,
                Err(e) => warn!(error = %format!("{e:#}"), "recording failed"),
            }
        }
        for path in saved {
            info!(path = %path.display(), "recording saved");
            self.queue_upload(path);
        }

        // Capture frames jitter around 16.7 ms; without a little slack a
        // 60 Hz limit would drop every frame that arrives slightly early and
        // halve the effective rate.
        let slack = self
            .live_interval
            .mul_f64(0.25)
            .min(Duration::from_millis(4));
        if self.last_live_at.elapsed() + slack >= self.live_interval {
            let mut live = self.session.live(out, &rfid, self.cfg.mqtt.live_playfield);
            let ts = std::mem::take(&mut live.ts);
            let key = serde_json::to_string(&live).unwrap_or_default();
            if key != self.last_live_key {
                live.ts = ts;
                live.seq = Some(self.live_seq);
                live.frame_age_ms = age_ms.map(|age| (age() * 10.0).round() / 10.0);
                self.live_seq += 1;
                if let Ok(json) = serde_json::to_string(&live) {
                    self.mqtt().publish_live(topic::LIVE, &json);
                }
                self.telemetry.live_sent();
                self.last_live_key = key;
                self.last_live_at = Instant::now();
            }
        }
    }

    /// Remember which session game the running recording belongs to.
    fn note_games(&mut self, events: &[SessionEvent]) {
        for event in events {
            match event {
                SessionEvent::Start(start) => {
                    self.last_game = Some(start.game_id.clone());
                    let recording = self.recording.as_ref().is_some_and(|(r, _)| r.recording());
                    if recording {
                        self.recording_game = Some(start.game_id.clone());
                    }
                }
                SessionEvent::DemoSkipped {
                    fingerprint,
                    frames,
                    score,
                } => {
                    self.demos_skipped += 1;
                    info!(fingerprint = %fingerprint, frames, score = ?score,
                          total = self.demos_skipped,
                          "attract-mode demo skipped: not published, not uploaded");
                    self.last_demo_at = Some(payload::now());
                    self.recording_demo = true;
                }
                _ => {}
            }
        }
    }

    /// A finished recording of an attract-mode demo: deleted, or kept for
    /// diagnosis with `session.demo.keep_recordings` (the newest few).
    fn discard_demo_recording(&mut self, path: &Path) {
        self.recording_demo = false;
        self.recording_game = None;
        if self.cfg.session.demo.keep_recordings {
            let dir = self.cfg.state_dir().join("demo");
            let kept = std::fs::create_dir_all(&dir).and_then(|()| {
                let name = path.file_name().unwrap_or_default();
                std::fs::rename(path, dir.join(name))
            });
            match kept {
                Ok(()) => {
                    prune_newest(&dir, DEMO_RECORDINGS_KEPT);
                    info!(dir = %dir.display(), "demo recording kept for diagnosis");
                    return;
                }
                Err(e) => warn!(error = %e, "could not keep the demo recording"),
            }
        }
        match std::fs::remove_file(path) {
            Ok(()) => info!(path = %path.display(), "demo recording deleted, not uploaded"),
            Err(e) => {
                warn!(error = %e, path = %path.display(), "could not delete the demo recording")
            }
        }
    }

    fn queue_upload(&mut self, path: PathBuf) {
        // A recording no announced game owns, of a demo (skipped, or still
        // held while the recorder already stopped), never leaves the station.
        if self.recording_game.is_none() && (self.recording_demo || self.session.holding()) {
            self.discard_demo_recording(&path);
            return;
        }
        self.recording_demo = false;
        let Some(queue) = &self.uploads else {
            self.recording_game = None;
            return;
        };
        // Normally the session game started while this recording ran; a
        // recording that began mid-game falls back to the last known game.
        let Some(game_id) = self
            .recording_game
            .take()
            .or_else(|| self.last_game.clone())
        else {
            warn!(path = %path.display(), "recording without a session game, not uploaded");
            return;
        };
        match queue.push(&UploadJob { game_id, path }) {
            Ok(()) => {
                if let Some(uploader) = &self.uploader {
                    uploader.notify();
                }
            }
            Err(e) => error!(error = %format!("{e:#}"), "could not queue recording upload"),
        }
    }

    fn publish_events(&self, events: Vec<SessionEvent>) {
        for event in events {
            let (suffix, json) = match &event {
                SessionEvent::Start(p) => (topic::GAME_START, serde_json::to_string(p)),
                SessionEvent::Cheat(p) => (topic::CHEAT, serde_json::to_string(p)),
                SessionEvent::End(p) => (topic::GAME_END, serde_json::to_string(p)),
                // Local only: a demo leaves no trace on the host.
                SessionEvent::DemoSkipped { .. } => continue,
            };
            match json {
                Ok(json) => {
                    if let Err(e) = self.mqtt().publish_durable(suffix, json) {
                        // Disk trouble: still try to deliver it live.
                        error!(error = %format!("{e:#}"), suffix, "could not spool message");
                    }
                }
                Err(e) => error!(error = %e, suffix, "could not serialize message"),
            }
        }
    }

    fn set_capture(&mut self, status: CaptureStatus) {
        let (state, detail) = match &status {
            CaptureStatus::Opening => ("opening", None),
            CaptureStatus::Running { width, height } => ("ok", Some(format!("{width}x{height}"))),
            CaptureStatus::WaitingForDevice { path } => {
                ("waiting_for_device", Some(path.display().to_string()))
            }
            CaptureStatus::Failed { reason, retry_in } => (
                "reconnecting",
                Some(format!("{reason} (retry in {}s)", retry_in.as_secs())),
            ),
            CaptureStatus::Ended => ("ended", None),
        };
        match state {
            "ok" | "opening" => info!(capture = state, detail = ?detail, "capture status"),
            _ => warn!(capture = state, detail = ?detail, "capture status"),
        }
        self.capture = state;
        self.capture_detail = detail;
    }

    /// Periodic work: commands, player, status, pruning, watchdog.
    fn tick(&mut self, watchdog: &mut Watchdog) {
        for cmd in self.mqtt().take_commands() {
            self.handle_command(&cmd);
        }
        self.poll_update();
        self.poll_remote_restart();
        if self.remote.dirty && self.mqtt().connected() {
            self.publish_config();
        }

        let rfid = self.rfid_snapshot();
        let rfid_state = match &self.rfid {
            None => "disabled",
            Some(_) if rfid.connected => "ok",
            // A device answers but with an old protocol: needs a firmware update.
            Some(_) if rfid.protocol_error.is_some() => "outdated",
            Some(_) => "offline",
        };
        let player_key = (rfid.present.is_some(), rfid.present.clone(), rfid.connected);
        if self.last_player.as_ref() != Some(&player_key) {
            let payload = PlayerPayload {
                present: rfid.present.is_some(),
                player: rfid.present.clone(),
                rfid: rfid_state,
                ts: payload::now(),
            };
            if let Ok(json) = serde_json::to_string(&payload) {
                self.mqtt().publish_retained(topic::PLAYER, json);
            }
            self.last_player = Some(player_key);
        }

        let mut status = Status {
            state: "online",
            station: self.cfg.station.id.clone(),
            name: self.cfg.station.name.clone(),
            version: VERSION,
            capture: self.capture,
            capture_detail: self.capture_detail.clone(),
            lock: self.lock.clone(),
            game_state: game_state_str(self.game_state),
            rfid: rfid_state,
            reader_fw: rfid.info.as_ref().map(|i| i.fw.clone()),
            reader_serial: rfid.info.as_ref().map(|i| i.serial.clone()),
            game_id: self.session.game_id().map(str::to_owned),
            demo: self.session.demo_state(),
            demos_skipped: self.demos_skipped,
            last_demo_at: self.last_demo_at.clone(),
            fps: 0.0,
            dropped_frames: 0,
            perf: None,
            host: None,
            uptime_s: 0,
            ts: String::new(),
        };
        let key = serde_json::to_string(&status).unwrap_or_default();
        let interval = Duration::from_secs_f64(self.cfg.mqtt.status_interval_s.max(1.0));
        let changed = self.last_status_key.as_deref() != Some(key.as_str());
        let since = self.last_status_at.elapsed();
        // Changes go out promptly but at most every STATUS_MIN_GAP (a
        // flickering game state must not flood a retained topic).
        if (changed && since >= STATUS_MIN_GAP) || since >= interval {
            status.fps = self.telemetry.fps();
            status.dropped_frames = self.dropped_frames;
            status.perf = self.telemetry.perf().cloned();
            status.host = self.host.as_mut().map(|h| h.sample());
            status.uptime_s = self.started.elapsed().as_secs();
            status.ts = payload::now();
            if let Ok(json) = serde_json::to_string(&status) {
                self.mqtt().publish_retained(topic::STATUS, json);
            }
            self.last_status_key = Some(key);
            self.last_status_at = Instant::now();
        }

        if self.recording.is_some() && self.last_prune.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            self.last_prune = Some(Instant::now());
            health::prune_recordings(
                &self.cfg.recording_dir(),
                self.cfg.recording.keep_days,
                (self.cfg.recording.max_gb * 1024.0 * 1024.0 * 1024.0) as u64,
            );
        }

        let perf = self.telemetry.perf().cloned().unwrap_or_default();
        watchdog.tick(&format!(
            "capture {}, rfid {}, mqtt {}, {:.0}/{:.0} fps, {:.1}% dropped",
            self.capture,
            rfid_state,
            if self.mqtt().connected() {
                "ok"
            } else {
                "offline"
            },
            perf.fps,
            perf.capture_fps,
            perf.drop_rate * 100.0
        ));
    }

    fn handle_command(&mut self, raw: &str) {
        let parsed: Option<serde_json::Value> = serde_json::from_str(raw).ok();
        let kind = parsed
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(|t| t.as_str());
        match (kind, &self.rfid) {
            (Some(kind), Some(reader)) if READER_COMMANDS.contains(&kind) => {
                // Re-serialize: one compact line, no embedded newlines.
                let line = parsed.as_ref().map(|v| v.to_string()).unwrap_or_default();
                info!(kind, "forwarding command to the RFID reader");
                reader.send(line);
            }
            (Some(kind), None) if READER_COMMANDS.contains(&kind) => {
                warn!(kind, "command ignored: RFID reader disabled");
            }
            (Some("update"), _) => {
                if let Some(cmd) = &parsed {
                    self.start_update(cmd);
                }
            }
            (Some("station_config"), _) => {
                if let Some(cmd) = &parsed {
                    self.station_config(cmd);
                }
            }
            _ => warn!(command = raw, "ignoring unknown command"),
        }
    }

    /// `{"type":"station_config","op":"get"|"list_devices"|"set",...}`.
    fn station_config(&mut self, cmd: &serde_json::Value) {
        let op = cmd.get("op").and_then(|o| o.as_str()).unwrap_or("get");
        match op {
            "get" => {}
            "list_devices" => self.remote.devices = Some(scan_devices()),
            "set" => self.set_remote_config(cmd),
            other => warn!(op = other, "unknown station_config op"),
        }
        self.remote.dirty = true;
    }

    fn set_remote_config(&mut self, cmd: &serde_json::Value) {
        let Some(rev) = cmd.get("rev").and_then(|r| r.as_u64()) else {
            warn!("station_config set without a rev ignored");
            return;
        };
        let values = cmd
            .get("values")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let current = &self.remote.status;
        if current.rev == Some(rev) && current.values == values && current.state != "rejected" {
            return; // a repeat (e.g. after a reconnect): nothing to do
        }
        let source = &self.remote.source;
        let checked = StationConfig::check_remote(source.path.as_deref(), &values, &source.set)
            .and_then(|_| {
                let doc = RemoteDoc {
                    rev,
                    values: values.clone(),
                };
                remote::write(&remote::path(&self.cfg.state_dir()), &doc)
            });
        if let Err(e) = checked {
            let error = format!("{e:#}");
            warn!(rev, error = %error, "remote config rejected");
            self.remote.status.rev = Some(rev);
            self.remote.status.state = "rejected";
            self.remote.status.error = Some(error);
            return;
        }
        info!(rev, values = %values, "remote config stored");
        self.remote.status = RemoteStatus {
            rev: Some(rev),
            state: "pending",
            error: None,
            values,
        };
        self.remote.restart_after_game = true;
    }

    /// Restart for a stored remote config once no game is running.
    fn poll_remote_restart(&mut self) {
        if !self.remote.restart_after_game
            || self.session.game_id().is_some()
            || self.session.holding()
            || self.update.is_some()
        {
            return;
        }
        info!(rev = ?self.remote.status.rev, "restarting to apply the remote config");
        self.remote.status.state = "restarting";
        self.publish_config();
        self.remote.restart_after_game = false;
        self.exit_for_restart = true;
    }

    fn publish_config(&mut self) {
        let report = ConfigReport {
            station: self.cfg.station.id.clone(),
            version: VERSION,
            rev: self.remote.status.rev,
            state: self.remote.status.state,
            error: self.remote.status.error.clone(),
            values: self.remote.status.values.clone(),
            effective: serde_json::to_value(self.cfg.masked()).unwrap_or_default(),
            locked: self.remote.locked.clone(),
            allowed: remote::ALLOWED,
            devices: self.remote.devices.clone(),
            ts: payload::now(),
        };
        if let Ok(json) = serde_json::to_string(&report) {
            self.mqtt().publish_retained(topic::CONFIG, json);
            self.remote.dirty = false;
        }
    }

    fn shutdown(&mut self) {
        info!("shutting down");
        let events = self.session.shutdown();
        self.note_games(&events);
        self.publish_events(events);
        let mut saved = None;
        if let Some((recorder, sink)) = &mut self.recording {
            match sink.finalize(recorder) {
                Ok(Some(path)) => {
                    info!(path = %path.display(), "recording saved");
                    saved = Some(path);
                }
                Ok(None) => {}
                Err(e) => warn!(error = %format!("{e:#}"), "recording finalize failed"),
            }
        }
        if let Some(path) = saved {
            self.queue_upload(path);
        }
        if let Some(uploader) = &self.uploader {
            // Pending jobs survive a restart; this only avoids a needless delay.
            uploader.drain(Duration::from_secs(10));
        }
        if let Some(mqtt) = self.mqtt.take() {
            mqtt.shutdown(&self.cfg.station.id);
        }
        // Dropping the reader joins its thread.
        self.rfid = None;
    }
}
