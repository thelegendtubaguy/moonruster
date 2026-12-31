// Python's shutil (move, copy2, copytree) and str(OSError), as Moonraker's
// file manager uses them
use crate::pycompat::posixpath::join;
use std::path::Path;

fn path_join(a: &str, b: &str) -> String {
    join(a, &[b])
}

/// python's str(OSError)
pub fn py_os_error(e: &std::io::Error, path: &str) -> String {
    match e.raw_os_error() {
        Some(code) => {
            let msg = std::io::Error::from_raw_os_error(code).to_string();
            let msg = msg.split(" (os error").next().unwrap_or(&msg).to_string();
            format!("[Errno {}] {}: '{}'", code, msg, path)
        }
        None => e.to_string(),
    }
}


/// shutil.move(src, dst), returns the final destination
pub fn shutil_move(src: &str, dst: &str) -> Result<String, String> {
    let mut real_dst = dst.to_string();
    if Path::new(dst).is_dir() {
        let base = Path::new(src.trim_end_matches('/')).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        real_dst = path_join(dst, &base);
        if Path::new(&real_dst).exists() {
            return Err(format!("Destination path '{}' already exists", real_dst));
        }
    }
    match std::fs::rename(src, &real_dst) {
        Ok(_) => Ok(real_dst),
        Err(_) => {
            if Path::new(src).is_dir() {
                shutil_copytree(src, &real_dst)?;
                std::fs::remove_dir_all(src).map_err(|e| e.to_string())?;
            } else {
                replace_with_copy(src, &real_dst)?;
                std::fs::remove_file(src).map_err(|e| e.to_string())?;
            }
            Ok(real_dst)
        }
    }
}

/// The start of the name of a file still being written. The file manager
/// neither lists nor announces them
pub const PARTIAL_PREFIX: &str = ".moonruster-partial-";

/// Writes a file under a name of its own and renames it over dst once it is
/// whole. A full disk then leaves what dst was before
pub fn write_beside(dst: &Path, write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> Result<(), String> {
    let err = |e: std::io::Error| py_os_error(&e, &dst.to_string_lossy());
    let partial = dst.with_file_name(format!("{}{}", PARTIAL_PREFIX, uuid::Uuid::new_v4().simple()));
    let res = std::fs::File::create(&partial).and_then(|mut f| write(&mut f)).and_then(|_| std::fs::rename(&partial, dst));
    if res.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    res.map_err(err)
}

/// Moves a file between file systems
fn replace_with_copy(src: &str, dst: &str) -> Result<(), String> {
    let mut fin = std::fs::File::open(src).map_err(|e| py_os_error(&e, src))?;
    write_beside(Path::new(dst), |fout| copy_open(&mut fin, fout))
}

fn copy_with_meta(src: &str, dst: &str) -> Result<(), String> {
    // copyfile + copystat.  The times are set on the open file before it is
    // closed, so the single inotify CLOSE_WRITE already sees the copied mtime
    // (python sets them by path right after closing, which usually wins the
    // race with its observer)
    let mut fin = std::fs::File::open(src).map_err(|e| py_os_error(&e, src))?;
    let is_new = !Path::new(dst).exists();
    let mut fout = std::fs::File::create(dst).map_err(|e| py_os_error(&e, dst))?;
    copy_open(&mut fin, &mut fout).map_err(|e| {
        // what fits on a full disk isn't a copy
        if is_new {
            let _ = std::fs::remove_file(dst);
        }
        py_os_error(&e, dst)
    })
}

fn copy_open(fin: &mut std::fs::File, fout: &mut std::fs::File) -> std::io::Result<()> {
    let meta = fin.metadata()?;
    std::io::copy(fin, fout)?;
    let _ = fout.set_permissions(meta.permissions());
    if let (Ok(a), Ok(m)) = (meta.accessed(), meta.modified()) {
        let _ = fout.set_times(std::fs::FileTimes::new().set_accessed(a).set_modified(m));
    }
    Ok(())
}

/// shutil.copy2(src, dst)
pub fn shutil_copy2(src: &str, dst: &str) -> Result<String, String> {
    let mut real = dst.to_string();
    if Path::new(dst).is_dir() {
        real = path_join(dst, &Path::new(src).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
    }
    copy_with_meta(src, &real)?;
    Ok(real)
}

/// shutil.copytree(src, dst)
pub fn shutil_copytree(src: &str, dst: &str) -> Result<String, String> {
    if Path::new(dst).exists() {
        return Err(format!("[Errno 17] File exists: '{}'", dst));
    }
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for e in std::fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let s = path_join(src, &name);
        let d = path_join(dst, &name);
        let ft = e.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            let target = std::fs::read_link(&s).map_err(|e| e.to_string())?;
            if Path::new(&s).is_dir() {
                shutil_copytree(&s, &d)?;
            } else {
                let _ = target;
                copy_with_meta(&s, &d)?;
            }
        } else if ft.is_dir() {
            shutil_copytree(&s, &d)?;
        } else {
            copy_with_meta(&s, &d)?;
        }
    }
    Ok(dst.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // a write that fails part way, as on a full disk, leaves the file that was there
    #[test]
    fn a_failed_write_leaves_the_old_file() {
        let dir = std::env::temp_dir().join(format!("shutil-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let dst = dir.join("part.gcode");
        std::fs::write(&dst, "G28").unwrap();
        let res = write_beside(&dst, |f| {
            std::io::Write::write_all(f, b"G1 X")?;
            Err(std::io::Error::from_raw_os_error(28))
        });
        assert!(res.unwrap_err().starts_with("[Errno 28] No space left on device"));
        assert_eq!(std::fs::read(&dst).unwrap(), b"G28");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        write_beside(&dst, |f| std::io::Write::write_all(f, b"G1")).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"G1");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
