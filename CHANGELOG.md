# Changelog

The section of a version is the text of its GitHub release
(`.github/scripts/release_notes.py`). NestrisLTM reads the station packages
of a release (`nestris-station_<version>-1_<arch>.deb`) for station updates.

## 0.6.2

- **Updates from the host finish on their own.** The package's postinst
  restarts `nestris-station-update.service`, which killed the update helper
  running in it: no result, the old program kept running and the host showed
  "installing" forever. The helper now continues in its own transient unit.
- The station no longer waits for `network-online.target` at boot, so a
  highscore station without any network starts without delay.

## 0.6.1

- **Recording uploads no longer get stuck behind one game.** A recording
  the host answered with `404` (game not known yet, or never: e.g. a game
  that stays unfinished there) held back every newer recording until it
  expired (on the highscore station up to 30 days). Now only that one job
  waits; the queue goes on with the next ones. Host outages (network,
  `401/403`, `5xx`) still pause the queue in order.

## 0.6.0

- **Updates while a game runs**: an update command with
  `"allow_running": true` starts even during a game. NestrisLTM 0.10.0 sends
  it, because starting an update there is the crew's deliberate decision;
  the running game is cut off. Without the field a running game still
  refuses the update, as before. See `docs/STATION.md`, *Updates*.

## 0.5.0

- **PC readings in `status`**: a new `host` object reports the measured clock
  per core and a `throttled` flag (a busy CPU held below its full clock), CPU/GPU temperature, power where the hardware
  measures it (else `null`, with the TDP as `power_cap_w`), memory and swap,
  CPU/memory/disk pressure, 5/15-minute load, the CPU use of the station and
  its ffmpeg, free space for recordings and the PC's uptime. NestrisLTM shows
  them on its *Leistung* tab. See `docs/STATION.md`, `status`.

## 0.4.0

- **Attract-mode demo detection**: the NES Tetris demo (title screen left
  alone) is no longer recorded as a game. The station compares games started
  from the title screen with known demo fingerprints and drops a demo
  entirely, also when it is aborted early: no `game_start`/`game_end`, no
  recording, no upload. Games started through the type/level select are real
  at once and never delayed; any doubt makes a game real. See
  `docs/STATION.md`, "Demo detection".
- `status` and `live` carry `demo` (`checking` / `demo` / `null`); `status`
  also `demos_skipped` and `last_demo_at`.
- `[session.demo]` config (remote-settable); extra fingerprints for other ROMs
  in `/etc/nestris-station/demo/*.json`.
- `nestris demo learn` / `nestris demo check`: learn a fingerprint from
  recordings of a demo, check recordings against the known demos.
- A finished recording that belongs to no announced game is no longer
  uploaded under the previous game's id when it is a demo.

## 0.3.1

- **Fixed wrong scores**: a station could switch to reading SCORE as a
  base-16 number (one unreadable frame or 60 frames were enough) and stayed
  there across games until it restarted, so 025782 was reported as 153474.
  Values are now always decimal and the base latch is gone.
- `recognition.score_base` defaults to `dec`. `hex` allows `A`-`F` in the top
  digit only, `auto` does so from 900 000 points on.
  `score_base_latch_frames` still loads but has no effect.
- `score_suspect` in `live`: the score is above what the lines allow.

## 0.3.0

- **Station remote configuration**: NestrisLTM sets the station config
  (`station_config` command, retained `config` topic); stored in
  `<state_dir>/remote.json` between `station.toml` and env/`--set`, applied
  by a restart after the running game. Identity, broker, host and paths are
  never remote-settable; an invalid set is rejected and changes nothing.
- **Station performance telemetry**: `perf` in the status (capture and
  processed fps, drop rate, missing frames, engine ms, frame age, live rate,
  CPU) and `seq` / `frame_age_ms` in `live`.
- **`nestris-station bench`**: the capture + engine pipeline on the station
  itself, a file paced in real time (drops like a live device) or the device.
- **Downscaling**: `capture.lowres` (MJPEG decode at 1/2^n size); files are
  decoded like the device (`capture.scale_*`). CLI: `--scale WxH` and
  `--lowres N` for `run`, `bench`, `screens eval`; `bench --json`,
  `--decode-only`; new `nestris compare` (field agreement of two runs).
  Results: `docs/DOWNSCALE.md`.

## 0.2.0

First release of nestris-core: the Rust recognition engine for NES Tetris
and the headless tournament station.

- **Engine**: score, lines, level, next piece, playfield and statistics from
  the console picture (wire-compatible with NestrisLTM_OCR, golden tests),
  cheat detection, validation, NGF recordings.
- **Apps**: command line tool, desktop GUI (egui), Qt GUI, web GUI (wasm);
  Windows builds include ffmpeg.
- **Station 0.2.0** (Debian 12, amd64 and arm64 packages): capture, card
  reader protocol v2 (nestris-rfid-reader 1.0.0), MQTT to NestrisLTM with
  durable delivery, live playfield at 60 Hz, recording upload, self-healing
  under systemd.
- **Station updates from NestrisLTM**: the station checks the release
  signature itself, a root helper installs the package; the card reader is
  flashed with esptool (`sudo apt install esptool`).
