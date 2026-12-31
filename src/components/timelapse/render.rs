// The video of a print, and the archive of its pictures
//
// The video is made in a folder of its own from links to the pictures, so the
// next print can't take them away, and a picture taken meanwhile isn't in it.
// Klipper's print queue waits while either is saved (vo_print_queue/timelapse).

use super::*;
use crate::components::file_manager::{in_background, zip_flat};
use crate::components::shell_command::{shlex_split, RunOpts, ShellCommandFactory};
use crate::pycompat::shutil::shutil_move;
use std::fmt::Write;

const WORK_FOLDER: &str = ".render";
/// Below Moonraker's own priority, so a print and the screen keep the processor
const NICE_STEPS: usize = 15;
/// Klipper stops waiting for a server it doesn't hear from
const TELL_AT_LEAST: Duration = Duration::from_secs(10);
const TELL_STEP: Duration = Duration::from_secs(1);

pub(super) fn frame_name(number: usize) -> String {
    format!("frame{:06}.jpg", number)
}

pub(super) fn frame_number(path: &Path) -> Option<usize> {
    path.file_name()?.to_str()?.strip_prefix("frame")?.strip_suffix(".jpg")?.parse().ok()
}

/// The pictures in a folder, in order (blocking)
pub(super) fn frames_in(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut frames: Vec<PathBuf> = entries.map(|e| e.path()).filter(|p| frame_number(p).is_some()).collect();
    frames.sort_by_key(|p| frame_number(p));
    frames
}

async fn on_a_thread<T: Send + 'static>(f: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> Result<T, String> {
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => res.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// An argument as shlex.split takes it apart again
fn quoted(arg: &str) -> String {
    match arg.is_empty() || !arg.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c)) {
        true => format!("'{}'", arg.replace('\'', "'\"'\"'")),
        false => arg.into(),
    }
}

fn joined(args: &[String]) -> String {
    args.iter().map(|a| quoted(a)).collect::<Vec<_>>().join(" ")
}

/// ffmpeg's filter for the camera's rotation and flips
fn filter(rotation: f64, flip_x: bool, flip_y: bool) -> Option<String> {
    Some(match (rotation as i64, flip_x, flip_y) {
        (90, _, true) => "transpose=3".into(),
        (90, ..) => "transpose=1".into(),
        (180, ..) => "hflip,vflip".into(),
        (270, ..) => "transpose=2".into(),
        (degrees, ..) if degrees > 0 => format!("rotate={}", rotation.to_radians()),
        (_, true, true) => "hflip,vflip".into(),
        (_, true, false) => "hflip".into(),
        (_, false, true) => "vflip".into(),
        _ => return None,
    })
}

/// What is being saved, told to Klipper
#[derive(Default)]
pub(super) struct SavingState {
    running: Cell<usize>,
    telling: Cell<bool>,
    stopped: Cell<bool>,
    ended: tokio::sync::Notify,
}

impl SavingState {
    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.get()
    }
}

/// Something is saved for as long as this lives
pub(super) struct Saving(Rc<Timelapse>);

impl Drop for Saving {
    fn drop(&mut self) {
        let state = &self.0.saving;
        state.running.set(state.running.get() - 1);
        state.ended.notify_one();
    }
}

struct Video {
    name: String,
    preview: Option<String>,
}

impl Timelapse {
    pub(super) fn start_saving(self: &Rc<Self>) -> Saving {
        let state = &self.saving;
        if state.running.get() == 0 {
            state.stopped.set(false);
            self.progress.set(0);
        }
        state.running.set(state.running.get() + 1);
        if !state.telling.replace(true) {
            spawn(self.clone().tell_klipper());
        }
        Saving(self.clone())
    }

    async fn tell_klipper(self: Rc<Self>) {
        let tell = |progress: Value| async move {
            // an error is Klipper stopped or restarting, and no print can start then
            if let Err(e) = server().klippy_apis().send_klippy_request("vo_print_queue/timelapse", json!({"progress": progress}), None).await {
                log::debug!("timelapse: progress not told: {}", e.message);
            }
        };
        while self.saving.running.get() > 0 {
            let told = (self.progress.get(), std::time::Instant::now());
            tell(json!(told.0)).await;
            while self.saving.running.get() > 0 && self.progress.get() == told.0 && told.1.elapsed() < TELL_AT_LEAST {
                let _ = tokio::time::timeout(TELL_STEP, self.saving.ended.notified()).await;
            }
        }
        self.saving.telling.set(false);
        tell(Value::Null).await;
    }

    /// The operator starts the next print without waiting for the video
    pub(super) async fn stop_saving(&self) {
        if self.saving.running.get() == 0 {
            return;
        }
        log::info!("timelapse: the video is given up for the next print");
        self.saving.stopped.set(true);
        let video = self.video.borrow().clone();
        if let Some(video) = video {
            video.cancel(1).await;
        }
    }

    pub(super) async fn remove_frames(&self) {
        let _writing = self.frames_lock.lock().await;
        let folder = self.frames_dir.clone();
        let removed = on_a_thread(move || frames_in(&folder).iter().try_for_each(std::fs::remove_file)).await;
        if let Err(e) = removed {
            log::error!("timelapse: the last print's pictures can't be removed: {}", e);
        }
    }

    async fn frames(&self) -> Vec<PathBuf> {
        let folder = self.frames_dir.clone();
        on_a_thread(move || Ok(frames_in(&folder))).await.unwrap_or_default()
    }

    /// The print's name, by default of the one Klipper has
    async fn name_or_current(&self, print: Option<String>) -> String {
        if let Some(print) = print {
            return print;
        }
        let objects = json!({"print_stats": ["filename"]});
        let status = server().klippy_apis().query_objects(objects.as_object().unwrap_or(&Map::new())).await.unwrap_or_default();
        let name = status.get("print_stats").and_then(|s| s["filename"].as_str()).unwrap_or("");
        name.rsplit('/').next().unwrap_or("").to_string()
    }

    fn output_name(&self, print: &str) -> String {
        let (format, now) = (self.text("time_format_code"), chrono::Local::now());
        let mut time = String::new();
        if write!(time, "{}", now.format(&format)).is_err() {
            time = now.format("%Y%m%d_%H%M").to_string();
        }
        format!("timelapse_{}_{}", print, time.replace('/', "_"))
    }

    // ------------------------------------------------------------ archive

    pub(super) async fn save_frames(self: &Rc<Self>, print: Option<String>) -> Value {
        let done = |status: &str, msg: String| {
            log::info!("timelapse: {}", msg);
            json!({"action": "saveframes", "status": status, "msg": msg})
        };
        let frames = self.frames().await;
        if frames.is_empty() {
            return done("skipped", "no frames to save, skip".into());
        } else if self.zipping.get() {
            return done("running", "saving frames already".into());
        }
        let _zipping = Flag::set(&self.zipping);
        let _saving = self.start_saving();
        let name = format!("{}_frames.zip", self.output_name(&self.name_or_current(print).await));
        let path = self.out_dir.join(&name);
        match in_background("timelapse zip", move || zip_flat(&frames, &path)).await {
            Ok(()) => {
                let mut result = done("finished", format!("saved frames: {}", name));
                result["zipfile"] = json!(name);
                result
            }
            Err(e) => done("error", format!("Saving frames failed: {}", e.message)),
        }
    }

    // -------------------------------------------------------------- video

    /// Makes the video, and gives what the clients are told of it
    pub(super) async fn render(self: &Rc<Self>, print: Option<String>) -> Value {
        let mut result = json!({"action": "render"});
        let frames = self.frames().await;
        let (status, msg) = if frames.is_empty() {
            ("skipped", "no frames to render, skip".to_string())
        } else if self.rendering.get() {
            ("running", "render is already running".into())
        } else if !Path::new(&self.ffmpeg).is_file() {
            ("error", format!("{} not found, please install ffmpeg", self.ffmpeg))
        } else {
            let _rendering = Flag::set(&self.rendering);
            let _saving = self.start_saving();
            let print = self.name_or_current(print).await;
            let made = self.make_video(frames, &print, &mut result).await;
            let work = self.frames_dir.join(WORK_FOLDER);
            let _ = on_a_thread(move || std::fs::remove_dir_all(work)).await;
            match made {
                Ok(video) => {
                    let msg = format!("Rendering Video successful: {}", video.name);
                    result["filename"] = json!(video.name);
                    result["printfile"] = json!(print);
                    if let Some(preview) = video.preview {
                        result["previewimage"] = json!(preview);
                    }
                    ("success", msg)
                }
                Err(_) if self.saving.is_stopped() => ("error", "The video was given up for the next print".into()),
                Err(e) => ("error", format!("Rendering Video failed: {}", e)),
            }
        };
        log::info!("timelapse: {}", msg);
        result["status"] = json!(status);
        result["msg"] = json!(msg);
        result["uid"] = json!(*self.last_uid.borrow());
        self.notify(result.clone());
        result
    }

    async fn make_video(self: &Rc<Self>, frames: Vec<PathBuf>, print: &str, result: &mut Value) -> Result<Video, String> {
        // for the rotation and the flips
        self.read_webcam();
        let last = frames.last().cloned().unwrap_or_default();
        let work = self.frames_dir.join(WORK_FOLDER);
        let repeated = self.number("duplicatelastframe").max(0.0) as usize;
        let folder = work.clone();
        let count = on_a_thread(move || {
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir(&folder)?;
            let last = frames.last().cloned();
            let all = frames.into_iter().chain(std::iter::repeat_n(last.unwrap_or_default(), repeated));
            let mut count = 0;
            for frame in all {
                count += 1;
                let link = folder.join(frame_name(count));
                std::fs::hard_link(&frame, &link).or_else(|_| std::fs::copy(&frame, &link).map(|_| ()))?;
            }
            Ok(count)
        })
        .await?;

        let fps = match self.is_on("variable_fps") {
            true => (count as f64 / self.number("targetlength").max(1.0)).floor().min(self.number("variable_fps_max")).max(self.number("variable_fps_min")),
            false => self.number("output_framerate"),
        };
        let extra = shlex_split(&self.text("extraoutputparams"))?;
        let turned = filter(self.number("rotation"), self.is_on("flip_x"), self.is_on("flip_y"));
        let turn: Vec<String> = turned.map(|f| vec!["-vf".into(), f]).unwrap_or_default();
        let name = self.output_name(print);
        let video = work.join("video.mp4").to_string_lossy().to_string();
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        // for the four small cores of a printer
        let command = [
            args(&[&self.ffmpeg, "-nostats", "-progress", "pipe:1", "-r", &fps.to_string(), "-i", &work.join("frame%6d.jpg").to_string_lossy()]),
            turn.clone(),
            args(&["-threads", "0", "-preset", "ultrafast", "-tune", "stillimage", "-g", "60", "-crf", &self.text("constant_rate_factor")]),
            args(&["-vcodec", "libx264", "-pix_fmt", &self.text("pixelformat"), "-an"]),
            extra.clone(),
            args(&[&video, "-y"]),
        ]
        .concat();
        result["framecount"] = json!(count.to_string());
        let mut started = result.clone();
        started["status"] = json!("started");
        started["settings"] = json!({"framerate": fps as i64, "crf": self.number("constant_rate_factor") as i64, "pixelformat": self.text("pixelformat")});
        self.notify(started);
        self.run_ffmpeg(&command, count).await.map_err(|said| {
            result["cmd"] = json!(joined(&command));
            result["cmdresponse"] = json!(said);
            format!("{} : {}", joined(&command), said)
        })?;

        let (file, target) = (format!("{}.mp4", name), self.out_dir.join(format!("{}.mp4", name)));
        on_a_thread(move || shutil_move(&video, &target.to_string_lossy()).map(|_| ()).map_err(std::io::Error::other)).await?;
        let mut made = Video { name: file, preview: None };
        if self.is_on("previewimage") {
            let (preview, target) = (format!("{}.jpg", name), self.out_dir.join(format!("{}.jpg", name)));
            let copied = on_a_thread({
                let target = target.clone();
                move || std::fs::copy(&last, target)
            });
            match copied.await {
                Ok(_) if !(turn.is_empty() && extra.is_empty()) => {
                    let (from, to) = (work.join(frame_name(count)), target.to_string_lossy().to_string());
                    let command = [args(&[&self.ffmpeg, "-i", &from.to_string_lossy()]), turn, args(&["-an"]), extra, args(&[&to, "-y"])].concat();
                    if let Err(said) = self.run_ffmpeg(&command, 0).await {
                        log::info!("timelapse: the preview isn't turned: {}", said);
                    }
                    made.preview = Some(preview);
                }
                Ok(_) => made.preview = Some(preview),
                Err(e) => log::info!("timelapse: copying preview image failed: {}", e),
            }
        }
        Ok(made)
    }

    /// Runs ffmpeg. An error is the last it said
    async fn run_ffmpeg(self: &Rc<Self>, command: &[String], frames: usize) -> Result<(), String> {
        let factory = server().get::<ShellCommandFactory>().ok_or("No shell_command")?;
        if self.saving.is_stopped() {
            return Err("stopped".into());
        }
        let said: Rc<RefCell<String>> = Default::default();
        let (tl, heard) = (self.clone(), said.clone());
        let on_progress = Rc::new(move |line: Vec<u8>| tl.note_progress(&String::from_utf8_lossy(&line), frames));
        let on_error = Rc::new(move |line: Vec<u8>| *heard.borrow_mut() = String::from_utf8_lossy(&line).into_owned());
        let command = format!("nice -n {} {}", NICE_STEPS, joined(command));
        log::info!("timelapse: {}", command);
        let ffmpeg = ShellCommand::new(&command, Some(on_progress), Some(on_error), None, false, None).map_err(|e| e.message)?;
        *self.video.borrow_mut() = Some(ffmpeg.clone());
        let succeeded = ffmpeg.run(&factory, RunOpts { timeout: 9999.0, ..Default::default() }).await;
        *self.video.borrow_mut() = None;
        match succeeded {
            true => Ok(()),
            false => Err(said.take()),
        }
    }

    fn note_progress(&self, line: &str, frames: usize) {
        let Some(frame) = line.strip_prefix("frame=").and_then(|n| n.trim().parse::<usize>().ok()).filter(|_| frames > 0) else {
            return;
        };
        let percent = (frame * 100 / frames).min(100) as i64;
        if self.progress.replace(percent) != percent {
            self.notify(json!({"action": "render", "status": "running", "progress": percent}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_survives_its_quoting() {
        let args: Vec<String> = ["/usr/bin/ffmpeg", "it's 50% \"ä\".mp4", "", "a b", "$(x)", "-r"].map(String::from).to_vec();
        assert_eq!(shlex_split(&joined(&args)).unwrap(), args);
    }

    #[test]
    fn rotations_and_flips() {
        let turned: Vec<_> = [(0.0, false, false), (90.0, false, false), (90.0, false, true), (180.0, true, false), (270.0, false, false), (0.0, true, false), (0.0, true, true)]
            .map(|(r, x, y)| filter(r, x, y).unwrap_or_default())
            .to_vec();
        assert_eq!(turned, ["", "transpose=1", "transpose=3", "hflip,vflip", "transpose=2", "hflip", "hflip,vflip"]);
        assert!(filter(45.0, false, false).unwrap().starts_with("rotate=0.785398"));
    }
}
