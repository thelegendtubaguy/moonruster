// Pictures of a print, and the video made from them (from QIDI's copy of
// moonraker-timelapse's timelapse.py, and Valve Oil's changes to it in
// vo_moonraker_fixes.py)
//
// config/timelapse.cfg parks the head for a picture and keeps the print
// waiting, with the nozzle hot, until TIMELAPSE_TAKE_FRAME's takingframe is
// False. So the head is let go for every picture Klipper asks for, whether one
// is taken or not, and again when Klipper gets ready, for one an earlier
// server never let go. No picture is waited for longer than FRAME_TIME.

mod render;

use crate::common::*;
use crate::components::file_manager::FileManager;
use crate::components::history::History;
use crate::components::shell_command::ShellCommand;
use crate::components::webcam::WebcamManager;
use crate::confighelper::{Bounds, ConfigError, ConfigHelper};
use crate::pyfmt::py_str;
use crate::server::{server, spawn, Component};
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

const NAMESPACE: &str = "timelapse";
const EVENT: &str = "timelapse:timelapse_event";
/// The printer's own camera, as its picture is asked for
const OWN_CAMERA: [&str; 4] = [
    "http://localhost/webcam/?action=snapshot",
    "http://127.0.0.1/webcam/?action=snapshot",
    "http://localhost:8080/?action=snapshot",
    "http://127.0.0.1:8080/?action=snapshot",
];
/// Valve Oil's camera service. It wakes the camera and answers with a picture
/// taken after the request, where the camera's own server may send an older one
const CAMERA_SERVICE: &str = "http://127.0.0.1:7141/";
/// The most a picture from that service may take, which waits 0.9 s for a new one
const FRESH_FRAME_TIME: Duration = Duration::from_millis(1500);
/// The most any picture may take
const FRAME_TIME: Duration = Duration::from_secs(2);
/// How often Klipper is asked again to go on with a print that waits for it
const RELEASE_ATTEMPTS: usize = 5;
/// What the disk has to do when a print ends comes first
const RENDER_DELAY: Duration = Duration::from_secs(5);

/// The settings Klipper's macros need
const MACRO_SETTINGS: [(&str, &str); 14] = [
    ("ENABLE", "enabled"),
    ("VERBOSE", "gcode_verbose"),
    ("PARK_ENABLE", "parkhead"),
    ("PARK_POS", "parkpos"),
    ("CUSTOM_POS_X", "park_custom_pos_x"),
    ("CUSTOM_POS_Y", "park_custom_pos_y"),
    ("CUSTOM_POS_DZ", "park_custom_pos_dz"),
    ("TRAVEL_SPEED", "park_travel_speed"),
    ("RETRACT_SPEED", "park_retract_speed"),
    ("EXTRUDE_SPEED", "park_extrude_speed"),
    ("RETRACT_DISTANCE", "park_retract_distance"),
    ("EXTRUDE_DISTANCE", "park_extrude_distance"),
    ("PARK_TIME", "park_time"),
    ("FW_RETRACT", "fw_retract"),
];

/// The settings' defaults, which also say each one's type
fn defaults() -> Map<String, Value> {
    let Value::Object(defaults) = json!({
        "enabled": true,
        "mode": "layermacro",
        "camera": "",
        "snapshoturl": "http://localhost:8080/?action=snapshot",
        "stream_delay_compensation": 0.05,
        "gcode_verbose": false,
        "parkhead": false,
        "parkpos": "back_left",
        "park_custom_pos_x": 10.0,
        "park_custom_pos_y": 10.0,
        "park_custom_pos_dz": 0.0,
        "park_travel_speed": 100,
        "park_retract_speed": 15,
        "park_extrude_speed": 15,
        "park_retract_distance": 1.0,
        "park_extrude_distance": 1.0,
        "park_time": 0.1,
        "fw_retract": false,
        "hyperlapse_cycle": 30,
        "autorender": true,
        "constant_rate_factor": 23,
        "output_framerate": 30,
        "pixelformat": "yuv420p",
        "time_format_code": "%Y%m%d_%H%M",
        "extraoutputparams": "",
        "variable_fps": false,
        "targetlength": 10,
        "variable_fps_min": 5,
        "variable_fps_max": 60,
        "rotation": 0,
        "flip_x": false,
        "flip_y": false,
        "duplicatelastframe": 5,
        "previewimage": true,
        "saveframes": false,
    }) else {
        unreachable!()
    };
    defaults
}

/// Whether a stored value can stand in for the default
fn same_type(a: &Value, b: &Value) -> bool {
    match b {
        Value::Bool(_) => a.is_boolean(),
        Value::String(_) => a.is_string(),
        Value::Number(n) if n.is_i64() => a.is_i64(),
        _ => a.is_number(),
    }
}

/// The settings moonraker.conf has, which nothing else changes
fn fixed_settings(config: &ConfigHelper) -> Result<Map<String, Value>, ConfigError> {
    let options = config.get_options();
    let mut fixed = Map::new();
    for (name, default) in defaults().into_iter().filter(|(name, _)| options.contains_key(name)) {
        let value = match &default {
            Value::Bool(b) => json!(config.getboolean_or(&name, *b)?),
            Value::String(s) => json!(config.get_or(&name, s)?),
            Value::Number(n) if n.is_i64() => json!(config.getint_or(&name, n.as_i64().unwrap_or(0))?),
            _ => json!(config.getfloat_b(&name, default.as_f64(), Bounds::none())?),
        };
        fixed.insert(name, value);
    }
    Ok(fixed)
}

/// Sets a flag for as long as this lives
struct Flag<'a>(&'a Cell<bool>);

impl<'a> Flag<'a> {
    fn set(flag: &'a Cell<bool>) -> Self {
        flag.set(true);
        Flag(flag)
    }
}

impl Drop for Flag<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

async fn after(seconds: f64) {
    tokio::time::sleep(Duration::try_from_secs_f64(seconds).unwrap_or_default()).await;
}

pub struct Timelapse {
    config: RefCell<Map<String, Value>>,
    fixed: Map<String, Value>,
    out_dir: PathBuf,
    frames_dir: PathBuf,
    ffmpeg: String,
    client: reqwest::Client,
    frame_count: Cell<usize>,
    last_frame: RefCell<String>,
    /// one at a time writes or removes pictures
    frames_lock: tokio::sync::Mutex<()>,
    /// counts the prints, so a picture or a video of an earlier one is known
    print: Cell<u64>,
    last_uid: RefCell<String>,
    printing: Cell<bool>,
    hyperlapse: Cell<bool>,
    taking_frame: Cell<bool>,
    rendering: Cell<bool>,
    zipping: Cell<bool>,
    video: RefCell<Option<Rc<ShellCommand>>>,
    progress: Cell<i64>,
    saving: render::SavingState,
}

impl Timelapse {
    fn new(config: &ConfigHelper) -> Result<Rc<Self>, ConfigError> {
        let srv = server();
        let failed = |what: &str, e: String| ConfigHelper::error(format!("Section [timelapse]: {}: {}", what, e));
        let out_dir = crate::utils::expand_user(&config.get_or("output_path", "~/timelapse/")?);
        let frames_dir = crate::utils::expand_user(&config.get_or("frame_path", "/tmp/timelapse/")?);
        let ffmpeg = config.get_or("ffmpeg_binary_path", "/usr/bin/ffmpeg")?;
        let any_certificate = config.getboolean_or("wget_skip_cert_check", false)?;

        let mut settings = defaults();
        let stored = srv.database().get_item_sync(NAMESPACE, Some(&json!("config")), Some(json!({}))).unwrap_or_else(|e| {
            log::error!("timelapse: the stored settings can't be read: {}", e);
            Value::Null
        });
        for (name, value) in stored.as_object().cloned().unwrap_or_default() {
            if settings.get(&name).is_none_or(|default| same_type(&value, default)) {
                settings.insert(name, value);
            }
        }
        let fixed = fixed_settings(config)?;
        settings.insert("blockedsettings".into(), json!(fixed.keys().collect::<Vec<_>>()));
        settings.extend(fixed.clone());
        if !Path::new(&ffmpeg).is_file() {
            settings.insert("autorender".into(), json!(false));
            log::info!("timelapse: {} not found please install to use render functionality", ffmpeg);
        }

        for folder in [&frames_dir, &out_dir] {
            std::fs::create_dir_all(folder).map_err(|e| failed(&folder.to_string_lossy(), e.to_string()))?;
        }
        let fm = srv.get::<FileManager>().ok_or_else(|| ConfigHelper::error("Component (file_manager) not found"))?;
        fm.register_directory("timelapse", Some(&out_dir.to_string_lossy()), true);
        fm.register_directory("timelapse_frames", Some(&frames_dir.to_string_lossy()), false);
        let client = reqwest::Client::builder().danger_accept_invalid_certs(any_certificate).no_proxy().build();
        // the pictures of a print that went on while the server restarted
        let frames = render::frames_in(&frames_dir);
        let tl = Rc::new(Timelapse {
            config: RefCell::new(settings),
            fixed,
            out_dir,
            ffmpeg,
            client: client.map_err(|e| failed("the camera's client", e.to_string()))?,
            frame_count: Cell::new(frames.iter().filter_map(|f| render::frame_number(f)).max().unwrap_or(0)),
            last_frame: RefCell::new(frames.last().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into()).unwrap_or_default()),
            frames_dir,
            frames_lock: Default::default(),
            print: Cell::new(0),
            last_uid: RefCell::new("native".into()),
            printing: Cell::new(false),
            hyperlapse: Cell::new(false),
            taking_frame: Cell::new(false),
            rendering: Cell::new(false),
            zipping: Cell::new(false),
            video: RefCell::new(None),
            progress: Cell::new(0),
            saving: Default::default(),
        });
        // the history says when a print starts and ends
        srv.get::<History>().ok_or_else(|| ConfigHelper::error("Component (history) not found"))?;
        tl.clone().register().map_err(|e| failed("registration", e.message))?;
        Ok(tl)
    }

    fn register(self: Rc<Self>) -> Result<(), ServerError> {
        let srv = server();
        srv.register_notification(EVENT, None);
        let tl = self.clone();
        srv.on::<crate::events::KlippyReady>(move |_| {
            // Klipper may be busy with a long G-code, which nobody else waits for
            spawn(tl.clone().handle_klippy_ready());
        });
        let tl = self.clone();
        srv.on_values("history:history_changed", move |values| {
            if let Some(event) = values.first() {
                tl.handle_history(event);
            }
        });

        let remote = |name: &str, f: fn(&Rc<Self>, Map<String, Value>)| {
            let tl = self.clone();
            srv.register_remote_method(name, crate::components::klippy_connection::remote_method(move |args| f(&tl, args)))
        };
        remote("timelapse_newframe", |tl, args| tl.call_newframe(&args))?;
        remote("timelapse_saveFrames", |tl, _| in_background(tl, |tl| async move { drop(tl.save_frames(None).await) }))?;
        remote("timelapse_render", |tl, args| {
            let tl = tl.clone();
            let by_macro = is_true(args.get("byrendermacro"));
            spawn(async move {
                crate::server::contained(tl.render(None)).await;
                if by_macro {
                    // the macro keeps the print waiting for this
                    release("TIMELAPSE_RENDER", "render").await;
                }
            });
        })?;
        remote("vo_timelapse_stop", |tl, _| in_background(tl, |tl| async move { tl.stop_saving().await }))?;
        remote("vo_timelapse_wake", |tl, _| in_background(tl, |tl| async move { tl.wake_camera().await }))?;

        let tl = self.clone();
        srv.register_endpoint(
            "/machine/timelapse/render",
            RequestType::POST,
            callback(move |_| to_the_end(tl.clone(), |tl| async move { tl.render(None).await })),
        )?;
        let tl = self.clone();
        srv.register_endpoint(
            "/machine/timelapse/saveframes",
            RequestType::POST,
            callback(move |_| to_the_end(tl.clone(), |tl| async move { tl.save_frames(None).await })),
        )?;
        let tl = self.clone();
        srv.register_endpoint(
            "/machine/timelapse/settings",
            RequestType::GET | RequestType::POST,
            callback(move |req| {
                let tl = tl.clone();
                async move { tl.handle_settings(req).await }
            }),
        )?;
        let tl = self.clone();
        srv.register_endpoint(
            "/machine/timelapse/lastframeinfo",
            RequestType::GET,
            callback(move |_| {
                let info = json!({"framecount": tl.frame_count.get(), "lastframefile": *tl.last_frame.borrow()});
                async move { Ok(info) }
            }),
        )
    }

    fn text(&self, name: &str) -> String {
        self.config.borrow().get(name).map(py_str).unwrap_or_default()
    }

    fn number(&self, name: &str) -> f64 {
        self.config.borrow().get(name).and_then(Value::as_f64).unwrap_or(0.0)
    }

    fn is_on(&self, name: &str) -> bool {
        self.config.borrow().get(name) == Some(&Value::Bool(true))
    }

    fn is_hyperlapse(&self) -> bool {
        self.text("mode") == "hyperlapse"
    }

    fn notify(&self, event: Value) {
        server().send_event(EVENT, vec![event]);
    }

    // ----------------------------------------------------------- settings

    /// Takes the chosen camera's address, or else the first one's
    fn read_webcam(&self) {
        let cams = server().get::<WebcamManager>().map(|m| m.get_webcams()).unwrap_or_default();
        let mut config = self.config.borrow_mut();
        let chosen = config.get("camera").map(py_str).unwrap_or_default();
        if let Some(cam) = cams.get(&chosen).or_else(|| cams.values().next()).map(|c| c.as_dict()) {
            for (name, field) in [("snapshoturl", "snapshot_url"), ("flip_x", "flip_horizontal"), ("flip_y", "flip_vertical"), ("rotation", "rotation")] {
                if !self.fixed.contains_key(name) {
                    config.insert(name.into(), cam[field].clone());
                }
            }
        }
        let url = config.get("snapshoturl").map(py_str).unwrap_or_default();
        if !url.starts_with("http") {
            config.insert("snapshoturl".into(), json!(format!("http://localhost/{}", url.strip_prefix('/').unwrap_or(&url))));
        }
    }

    async fn handle_settings(self: Rc<Self>, req: WebRequest) -> ApiResult {
        if req.get_request_type() == RequestType::POST {
            let mut changed = Map::new();
            for (name, default) in defaults() {
                // the camera's address comes from the camera
                if !req.get_args().contains_key(&name) || name == "snapshoturl" {
                    continue;
                }
                let value = match &default {
                    Value::Bool(_) => json!(req.get_boolean(&name)?),
                    Value::String(_) => json!(req.get_str(&name)?),
                    Value::Number(n) if n.is_i64() => json!(req.get_int(&name)?),
                    _ => json!(req.get_float(&name)?),
                };
                changed.insert(name, value);
            }
            self.change_settings(changed).await?;
        }
        Ok(Value::Object(self.config.borrow().clone()))
    }

    async fn change_settings(self: &Rc<Self>, changed: Map<String, Value>) -> Result<(), ServerError> {
        let stored = changed.clone();
        let write = move |p: &mut crate::components::database::SqlProvider| {
            stored.into_iter().try_for_each(|(name, value)| p.insert_item(NAMESPACE, &json!(format!("config.{}", name)), value))
        };
        server().database().run(write).await?;
        self.config.borrow_mut().extend(changed.clone());
        if changed.contains_key("camera") {
            self.read_webcam();
        }
        let tl = self.clone();
        spawn(async move {
            if changed.contains_key("mode") {
                match tl.is_hyperlapse() {
                    true if tl.printing.get() && !tl.hyperlapse.get() => tl.start_hyperlapse().await,
                    false if tl.hyperlapse.get() => tl.stop_hyperlapse().await,
                    _ => {}
                }
            }
            if changed.contains_key("enabled") {
                tl.tell_enabled().await;
            }
            if MACRO_SETTINGS.iter().any(|(_, name)| changed.contains_key(*name)) {
                tl.set_up_macros().await;
            }
        });
        Ok(())
    }

    // ------------------------------------------------------------ Klipper

    async fn handle_klippy_ready(self: Rc<Self>) {
        self.release_forgotten().await;
        self.set_up_macros().await;
        self.stop_hyperlapse().await;
        self.tell_enabled().await;
    }

    /// Lets a print go on that waits for a picture or a video no server makes any more
    async fn release_forgotten(&self) {
        let waits = json!({"gcode_macro TIMELAPSE_TAKE_FRAME": ["takingframe"], "gcode_macro TIMELAPSE_RENDER": ["render"]});
        let Ok(status) = server().klippy_apis().query_objects(waits.as_object().unwrap_or(&Map::new())).await else {
            return;
        };
        let waits = |object: &str, variable: &str| status.get(object).and_then(|o| o.get(variable)) == Some(&json!(true));
        if waits("gcode_macro TIMELAPSE_TAKE_FRAME", "takingframe") {
            release("TIMELAPSE_TAKE_FRAME", "takingframe").await;
        }
        if waits("gcode_macro TIMELAPSE_RENDER", "render") && !self.rendering.get() {
            release("TIMELAPSE_RENDER", "render").await;
        }
    }

    async fn set_up_macros(&self) {
        let values: String = MACRO_SETTINGS.iter().map(|(name, setting)| format!(" {}={}", name, self.text(setting))).collect();
        run_gcode(&format!("_SET_TIMELAPSE_SETUP {}", values)).await;
    }

    async fn tell_enabled(&self) {
        run_gcode(&format!("SMART_STATUS TIMELAPSE={}", self.is_on("enabled") as u8)).await;
    }

    async fn start_hyperlapse(&self) {
        let (cycle, park_time) = (self.number("hyperlapse_cycle"), self.number("park_time"));
        if cycle - park_time < 1.0 {
            log::info!("WARNING: Blocked start of Hyperlapse, because hyperlapse_cycle ({}s) is smaller than or too close to park_time ({}s)", cycle, park_time);
            return;
        }
        run_gcode(&format!("HYPERLAPSE ACTION=START CYCLE={}", cycle)).await;
        self.hyperlapse.set(true);
    }

    async fn stop_hyperlapse(&self) {
        run_gcode("HYPERLAPSE ACTION=STOP").await;
        self.hyperlapse.set(false);
    }

    fn handle_history(self: &Rc<Self>, event: &Value) {
        let job = &event["job"];
        let tl = self.clone();
        match event["action"].as_str() {
            Some("added") => {
                self.print.set(self.print.get() + 1);
                self.frame_count.set(0);
                self.last_frame.borrow_mut().clear();
                self.printing.set(true);
                spawn(async move {
                    tl.remove_frames().await;
                    if tl.is_hyperlapse() {
                        tl.start_hyperlapse().await;
                    }
                });
            }
            Some("finished") => {
                self.printing.set(false);
                let status = job["status"].as_str().unwrap_or("").to_string();
                if status == "server_exit" {
                    return;
                }
                *self.last_uid.borrow_mut() = job["uid"].as_str().unwrap_or("native").into();
                let name = job["filename"].as_str().unwrap_or("unknown_job").rsplit('/').next().unwrap_or("").to_string();
                spawn(async move { tl.finish_print(name, &status).await });
            }
            _ => {}
        }
    }

    async fn finish_print(self: &Rc<Self>, name: String, status: &str) {
        let print = self.print.get();
        if self.is_on("enabled") && ["error", "cancelled", "klippy_shutdown", "klippy_disconnect"].contains(&status) {
            // what went wrong
            self.take_frame().await;
        }
        if self.is_hyperlapse() {
            self.stop_hyperlapse().await;
        }
        let (zip, video) = (self.is_on("saveframes"), self.is_on("autorender"));
        if !self.is_on("enabled") || !(zip || video) || print != self.print.get() {
            return;
        }
        // from here on, so a print that waits for its turn leaves the pictures alone
        let saving = if self.frame_count.get() > 0 { Some(self.start_saving()) } else { None };
        tokio::time::sleep(RENDER_DELAY).await;
        if print != self.print.get() || (saving.is_some() && self.saving.is_stopped()) {
            log::info!("timelapse: nothing is saved of {}, the next print starts", name);
            return;
        }
        if zip {
            self.save_frames(Some(name.clone())).await;
        }
        if video {
            self.render(Some(name)).await;
        }
    }

    // ----------------------------------------------------------- pictures

    /// Klipper asks for a picture, with the head parked when it is set to
    fn call_newframe(self: &Rc<Self>, args: &Map<String, Value>) {
        let park_time = self.number("park_time");
        spawn(async move {
            after(park_time).await;
            release("TIMELAPSE_TAKE_FRAME", "takingframe").await;
        });
        if !self.is_on("enabled") {
            log::info!("timelapse: picture ignored, the time-lapse is disabled");
        } else if self.is_hyperlapse() && !is_true(args.get("hyperlapse")) {
            log::info!("timelapse: a layer's picture ignored in hyperlapse mode");
        } else if self.is_hyperlapse() && self.taking_frame.get() {
            log::info!("timelapse: picture ignored, the last one is still being taken");
        } else {
            let tl = self.clone();
            spawn(async move {
                let _taking = Flag::set(&tl.taking_frame);
                after(tl.number("stream_delay_compensation")).await;
                tl.take_frame().await;
            });
        }
    }

    async fn take_frame(&self) {
        let print = self.print.get();
        self.read_webcam();
        let url = self.text("snapshoturl");
        let mut picture = Err(String::new());
        if OWN_CAMERA.contains(&url.as_str()) {
            picture = self.get(&format!("{}?action=snapshot&fresh=1", CAMERA_SERVICE), FRESH_FRAME_TIME).await;
        }
        if picture.is_err() {
            picture = self.get(&url, FRAME_TIME).await;
        }
        let _writing = self.frames_lock.lock().await;
        if print != self.print.get() {
            return;
        }
        let number = self.frame_count.get() + 1;
        let name = render::frame_name(number);
        let path = self.frames_dir.join(&name);
        let saved = match picture {
            Ok(data) => tokio::fs::write(&path, data).await.map_err(|e| e.to_string()),
            Err(e) => Err(e),
        };
        if print != self.print.get() {
            return;
        }
        match saved {
            Ok(()) => {
                self.frame_count.set(number);
                *self.last_frame.borrow_mut() = name.clone();
                self.notify(json!({"action": "newframe", "frame": number.to_string(), "framefile": name, "status": "success"}));
            }
            Err(e) => {
                log::info!("timelapse: no picture from {}: {}", url, e);
                let _ = tokio::fs::remove_file(&path).await;
                self.notify(json!({"action": "newframe", "status": "error"}));
            }
        }
    }

    async fn get(&self, url: &str, limit: Duration) -> Result<Vec<u8>, String> {
        let get = async { self.client.get(url).send().await?.error_for_status()?.bytes().await };
        match tokio::time::timeout(limit, get).await {
            Err(_) => Err(format!("no answer in {} s", limit.as_secs_f32())),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(data)) if data.is_empty() => Err("an empty answer".into()),
            Ok(Ok(data)) => Ok(data.to_vec()),
        }
    }

    /// Has the camera take every picture by the time one is asked for
    async fn wake_camera(&self) {
        if self.is_on("enabled") && OWN_CAMERA.contains(&self.text("snapshoturl").as_str()) {
            if let Err(e) = self.get(&format!("{}?action=wake", CAMERA_SERVICE), FRESH_FRAME_TIME).await {
                log::debug!("timelapse: the camera wasn't woken: {}", e);
            }
        }
    }
}

/// A flag from Klipper, whose macros send text
fn is_true(value: Option<&Value>) -> bool {
    value.is_some_and(|v| py_str(v).eq_ignore_ascii_case("true"))
}

fn in_background<Fut: std::future::Future<Output = ()> + 'static>(tl: &Rc<Timelapse>, f: fn(Rc<Timelapse>) -> Fut) {
    spawn(f(tl.clone()));
}

/// Does what a request asks for also when the client doesn't wait for it
async fn to_the_end<Fut: std::future::Future<Output = Value> + 'static>(tl: Rc<Timelapse>, f: fn(Rc<Timelapse>) -> Fut) -> ApiResult {
    tokio::task::spawn_local(f(tl)).await.map_err(|e| ServerError::exc(e.to_string()))
}

async fn run_gcode(script: &str) -> bool {
    let res = server().klippy_apis().run_gcode(script).await;
    if let Err(e) = &res {
        log::error!("timelapse: {}: {}", script, e.message);
    }
    res.is_ok()
}

/// Tells the macro that keeps the print waiting to let it go on
async fn release(name: &str, variable: &str) {
    for _ in 0..RELEASE_ATTEMPTS {
        if run_gcode(&format!("SET_GCODE_VARIABLE MACRO={} VARIABLE={} VALUE=False", name, variable)).await {
            return;
        }
        after(1.0).await;
    }
}

#[async_trait(?Send)]
impl Component for Timelapse {
    fn has_init(&self) -> bool {
        true
    }

    async fn component_init(self: Rc<Self>) -> Result<(), ServerError> {
        self.read_webcam();
        Ok(())
    }
}

pub fn load_component(config: &ConfigHelper) -> Result<Rc<Timelapse>, ConfigError> {
    Timelapse::new(config)
}
