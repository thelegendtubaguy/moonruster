# Moonruster, fork for QIDI printers

A Rust port of [Moonraker](https://github.com/Arksine/moonraker), the API server for
[Klipper](https://github.com/Klipper3d/klipper). **The port is the work of
[shawn-makes-stuff](https://github.com/shawn-makes-stuff) and the other authors of
[Rusti3D/moonruster](https://github.com/Rusti3D/moonruster)**, and most of this README is theirs.

This fork prepares it to stand in for Moonraker on QIDI printers that run
[Valve Oil](https://github.com/thelegendtubaguy/valve-oil). **It isn't ready for that.** It has
what QIDI's clients and Valve Oil use of the parts they added to Moonraker, compared with QIDI's server on a
stand-in Klipper, but nothing here has run on a printer. For any other printer, use Rusti3D/moonruster.

## What differs from Rusti3D/moonruster

The branch is `qidi`, from 0.2.1 (`c6bb370`). Each fix is a commit of its own, so any of them can go
back to the original.

| Change | Why |
| --- | --- |
| It can't update itself, and `[update_manager]` and `[analysis]` are Cargo features that are off | What installs it on a printer also updates it, and checks what it installs |
| It doesn't rewrite its unit file or `moonraker.conf`, and never tries a password | The same. Shutdown, reboot and service calls work as Moonraker's do |
| Python components are off by default | A static program can't load them |
| Archives, uploads and object processing go through files in pieces | The printers have about 200 MB of memory free while they print, and print files can be larger |
| An upload is stored whole or refused, and a refused one leaves the file that was there | A full disk could cut a print file short without a word |
| A client that stops reading is dropped once 4 MB of updates wait for it | They used to pile up without a limit |
| The database has a thread of its own, and listings are read on other threads | Everyone waited while one client's request read or wrote the disk |
| Pages of other websites are refused unless `cors_domains` has them, and a client is trusted for its address only when it used an IP address or a local name, or one `cors_domains` or `allowed_hosts` has | Moonraker's own checks since December 2026. A name such as `printer.example.com` needs a line in `cors_domains` |
| A panic ends the request it is in, and is logged | It could leave a client without an answer, or stop the file manager |
| It answers systemd's watchdog, and only while it answers its own requests | A server that hangs, or never got its port, is started again |
| A soft limit on its memory isn't passed on to the programs it runs | ffmpeg needs more memory than the server may have |
| `--unsupported <configfile>` names the sections it would leave out | What installs it can say so before it takes over |
| Announcements are fetched only with an `[announcements]` section, and `usb.ids` never | It connects to nothing the configuration doesn't ask for. USB devices keep the names they give themselves, or those of a `usb.ids` that is already there |
| One pinned toolchain and container build, checks for every push, no releases | A build can be repeated and compared |

What QIDI and Valve Oil added to Moonraker, as the printers' server does it. Differences are in the table too:

| Part | Differs from QIDI's |
| --- | --- |
| The settings table, `server.database.config.*`, with the record of a print that a resume after a power loss needs, `printer.print.power_off_print`, and `server.history.update.one_job_id`. Either server can take over the database from the other | A resume without a record is refused. A list stored as a setting reads back as JSON. LAN only mode stays on and the AI detections off, as Valve Oil keeps them |
| Print start: `.cache` emptied and filled off the server's thread, with `plateindex`, `uid` and `need_extract`, one start at a time and none during a print | A file that is missing or outside of `gcodes` is refused before anything is touched, and so is a start Klipper can't take. `fileurl` is refused, as QIDI's cloud isn't used. No console line with the file's metadata |
| The time-lapse, as Valve Oil's Moonraker has it, with `[timelapse]`, `machine.timelapse.*`, and what the macros in `timelapse.cfg` call | The head is let go for every picture Klipper asks for, taken or not, and again after a restart of the server. A picture that fails leaves no file. The video is made from links to the pictures, so the next print can't cut it short. Klipper hears of it from the end of the print on. The archive of the pictures has the print's name, and a turned video a turned preview |
| Sliced `.3mf` files: their metadata with each plate's (`vo_plates`), `used_extruders`, `preset_colours`, the names of the plates' pictures, `metascan`, and an upload that starts its print | An upload that names no plate prints the one the file was sliced from. What the archive doesn't say is left out rather than ending in no metadata at all. The pictures keep the file's name after a move, a file copied into the folder is announced, and the file's last print is kept when it is read again. What QIDI's Moonraker read of a file isn't read again, and it takes what this one read |
| `machine_name` and `dev_name` in the system information, no object outlines in a status, and no login for the printer's own programs with `force_logins` | A request the printer's nginx passes on for another computer needs the login. A name that can't be kept is logged rather than an error |
| `/api/qidiclient/*`, which an agent answers, and `printer.connection.send_event_to_all` | An agent that comes back takes over its name and methods from its lost connection. An agent's error says less |
| Valve Oil's spools: the tags, places and slots of a Spoolman server's spools, and the printer's own spool library when there is no `[spoolman]` section | None were found |

Left out, as nothing of Valve Oil's or QIDI's slicers asks for it: QIDI's cloud and its MQTT service, the
status copies for its touchscreen app, `/server/client/info`, `/server/files/delete_batch_file`, and the table of system
statistics.

## Build and test

```bash
tools/container.sh fetch    # the crates in Cargo.lock, with a network
tools/container.sh test     # without one
tools/container.sh build    # the static arm64 program and its SHA-256
```

This needs Docker on an arm64 computer. The program is `~/.cache/moonruster/dist/moonruster-linux-aarch64`.
The same source gives the same bytes. The plugin sources compile with `--features plugins`, but this
fork doesn't test them.

---

# Moonruster

A Rust port of [Moonraker](https://github.com/Arksine/moonraker), the API server for
[Klipper](https://github.com/Klipper3d/klipper). It is meant as a drop-in replacement: it reads the
same `moonraker.conf`, uses the same database file and data folder, and serves the same HTTP,
websocket, unix socket and MQTT APIs, so Mainsail, Fluidd, KlipperScreen, slicer uploads and other
Moonraker clients work without changes.

Ported from Moonraker at commit `b559b9a` (reports itself as `v0.11.0-4-gb559b9a`, API 1.5.0).

## Status

All 37 Moonraker components are ported. Behaviour is checked by running Moonraker and Moonruster
side by side against the same Klipper setup and diffing every response and notification (see
`tools/` and `STATUS.md`).

In daily use on a real printer: an Elegoo Centauri Carbon (armv7, 115 MB RAM), where Moonruster is
the API server of the [Rusticc](https://github.com/Rusti3D/rusticc) firmware since its first release,
serving Mainsail, the webcam, uploads, history and the update manager.

Tested against mocks only, not yet on real hardware or services: GPIO, buttons, RF/GPIO power, TD-1,
WLED over serial, uhubctl, real smart plugs, Spoolman and SimplyPrint cloud.

Known differences from Moonraker:

- The update manager is left out unless it is built with `--features update-manager`, and never updates
  Moonruster itself.
- Thumbnails generated for the 32x32 preview can differ by a few bytes from Pillow's output.
- Pre-SQLite (LMDB) databases are not converted.
- The `Server` header reports `Moonruster/<version>`.

## Performance

Synthetic benchmarks, Moonraker `9e676eba` (Python 3.13) vs Moonruster, same config, x86_64.
"Own memory" is the process's anonymous memory (`Pss_Anon`); code mapped from the program files
(about 15 MB for either) is left out because the kernel can drop it under memory pressure.

With a fake Klipper streaming realistic print status (toolhead, extruder, bed, motion report...)
to websocket clients subscribed like Mainsail, 30 s per run:

| | Moonraker | Moonruster |
| --- | --- | --- |
| Idle, CPU | 0.08 s | 0.03 s |
| 20 status updates/s, 2 clients, CPU | 0.57 s | 0.22 s |
| Own memory | 35 MB | 2.1 MB |

With 200 G-code files and no Klipper:

| | Moonraker | Moonruster |
| --- | --- | --- |
| Startup CPU | 1.84 s | 0.39 s |
| CPU for 3,500 API requests | 28.4 s | 2.6 s |
| `/server/files/list` (200 files) | 18 req/s | 212 req/s |

On a printer (Elegoo Centauri Carbon, armv7, 115 MB RAM), both serving the same live setup (Mainsail,
Klipper, webcam) in turns, measured 2026-10-25 against COSMOS's own Moonraker (which already uses lazy
imports):

| Per 30 s | Moonraker | Moonruster |
| --- | --- | --- |
| CPU, idle | 0.92 s | 0.33 s |
| CPU, 2 Mainsail-like clients + ~5 requests/s | 4.68 s | 1.56 s |
| Own memory (RAM + zram) | 21.7 MB | 4.4 MB |
| System `MemAvailable` | 39.9 MB | 56.6 MB |

The real-world gap is smaller than the synthetic one above: a real Klipper, file list, history and webcam
add data on both sides, and COSMOS trims its Python.

A memory pass since then (2026-10-26: compact temperature and console stores, one copy of Klipper's
status per subscription, small websocket and Klipper read buffers) brought Moonruster's own memory on
the same printer from 4.3 MB to 2.7 MB, measured in alternating runs with one Mainsail client.

Reproduce the first table with `tools/bench.sh` (it starts `tools/mock_klippy.py` and
`tools/ws_clients.py`, which needs `tornado`, e.g. from Moonraker's virtualenv):

```bash
PY=~/moonraker-env/bin/python tools/bench.sh target/release/moonruster
PY=~/moonraker-env/bin/python tools/bench.sh ~/moonraker-env/bin/python ~/moonraker/moonraker/moonraker.py
RATE=0.001 CLIENTS=0 tools/bench.sh target/release/moonruster    # idle
```

On a printer, compare the running service's own memory with
`grep -e Pss_Anon -e SwapPss /proc/$(pidof moonruster)/smaps_rollup` (or the Moonraker pid).

## Python

Moonruster does not need Python. Object processing for cancel-object (`enable_object_processing`)
is built in, a port of the `preprocess-cancellation` package that produces byte-identical output.

The one exception is notifications: `[notifier ...]` sections deliver through the `apprise` command
(`sudo apt install apprise`), the same Apprise library Moonraker uses. Without it notifications
log an error and everything else runs normally.

## Install

See [docs/INSTALL.md](docs/INSTALL.md). Nothing is built on the printer: from a PC, with the
repo checked out,

```bash
scripts/remote-install.sh pi@printer.local       # swaps an existing moonraker.service over
scripts/remote-install.sh pi@printer.local -r    # goes back to Moonraker
```

copies a static binary for the printer's architecture from `dist/` and swaps the service over SSH.

## Command line

Same options and environment variables as Moonraker:

```
moonruster [-d <data path>] [-c <configfile>] [-l <logfile>] [-u <unixsocket>] [-n] [-s] [-v] [-g] [-o]
```

`MOONRAKER_DATA_PATH`, `MOONRAKER_CONFIG_PATH`, `MOONRAKER_LOG_PATH`, `MOONRAKER_UDS_PATH`,
`MOONRAKER_DISABLE_FILE_LOG`, `MOONRAKER_VERBOSE_LOGGING` and the rest work the same way.

## License

GPL-3.0, as Moonraker. See [LICENSE](LICENSE). Moonraker is by Eric Callahan and its contributors.
Moonruster is by its authors at [Rusti3D/moonruster](https://github.com/Rusti3D/moonruster).
