// /server/files/zip: an archive written piece by piece on a thread of its own

use super::paths::PathRules;
use super::*;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;

type Writer = zip::ZipWriter<std::io::BufWriter<std::fs::File>>;

/// Adds a file as its path below the root's parent folder. False when it may not be read
fn add(zw: &mut Writer, path: &Path, parent: &Path, method: zip::CompressionMethod) -> Result<bool, ServerError> {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    let mut opts = zip::write::SimpleFileOptions::default()
        .compression_method(method)
        .unix_permissions(meta.mode() & 0o7777)
        // sizes of 4 GB and more need the wider fields, chosen before the data. A
        // log can still grow while it is read
        .large_file(meta.len() >= 0xF000_0000);
    let local = chrono::DateTime::from_timestamp(meta.mtime(), 0).map(|d| d.with_timezone(&chrono::Local).naive_local());
    if let Some(m) = local {
        use chrono::{Datelike, Timelike};
        let parts = [m.month(), m.day(), m.hour(), m.minute(), m.second()].map(|p| p as u8);
        let year = u16::try_from(m.year()).unwrap_or(0);
        if let Ok(dt) = zip::DateTime::from_date_and_time(year, parts[0], parts[1], parts[2], parts[3], parts[4]) {
            opts = opts.last_modified_time(dt);
        }
    }
    let name = path.strip_prefix(parent).unwrap_or(path).to_string_lossy().to_string();
    zw.start_file(name, opts).map_err(|e| ServerError::exc(e.to_string()))?;
    std::io::copy(&mut file, zw)?;
    Ok(true)
}

fn write(rules: &PathRules, items: &[String], dest: &Path, store_only: bool) -> Result<(), ServerError> {
    let method = if store_only { zip::CompressionMethod::Stored } else { zip::CompressionMethod::Deflated };
    let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(std::fs::File::create(dest)?));
    let mut added = std::collections::HashSet::new();
    let mut is_new = |p: &Path| std::fs::metadata(p).map(|m| added.insert((m.dev(), m.ino())));
    for item in items {
        let (root, path) = rules.convert_request_path(item)?;
        let root_path = rules.roots.get(&root).cloned().unwrap_or_default();
        let parent = Path::new(&root_path).parent().unwrap_or(Path::new("/"));
        rules.check_reserved_path(&path, false)?;
        let path = Path::new(&path);
        if path.is_file() {
            if is_new(path)? && !add(&mut zw, path, parent, method)? {
                return Err(ServerError::exc(format!("[Errno 13] Permission denied: '{}'", path.display())));
            }
        } else if path.is_dir() {
            for e in std::fs::read_dir(path)?.flatten() {
                let child = e.path();
                if child.is_file() && !rules.is_reserved_path(&child.to_string_lossy(), false) && is_new(&child)? {
                    add(&mut zw, &child, parent, method)?;
                }
            }
        } else if path.exists() {
            return Err(ServerError::bad(format!("Item at path '{}' is not a valid file or directory", item)));
        } else {
            return Err(ServerError::bad(format!("No file/directory exits at '{}'", item)));
        }
    }
    // the last buffered bytes too, or an archive cut off by a full disk looks whole
    let file = zw.finish().map_err(|e| ServerError::exc(e.to_string()))?;
    file.into_inner().map_err(|e| ServerError::from(e.into_error()))?;
    Ok(())
}

/// Archives the items (blocking) next to the temporary files, then moves the archive into place
pub(super) fn zip_files(rules: &PathRules, items: &[String], destination: &Path, store_only: bool) -> Result<(), ServerError> {
    let temp = std::env::temp_dir().join(format!("moonraker.zip-{}", uuid::Uuid::new_v4().simple()));
    let res = write(rules, items, &temp, store_only)
        .and_then(|_| shutil_move(&temp.to_string_lossy(), &destination.to_string_lossy()).map_err(ServerError::bad));
    if res.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    res.map(|_| ())
}

/// Archives files (blocking) by their names alone, uncompressed, as pictures are already
pub(crate) fn zip_flat(files: &[PathBuf], destination: &Path) -> Result<(), ServerError> {
    let unfinished = destination.with_extension("zip.part");
    let write = || -> Result<(), ServerError> {
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(std::fs::File::create(&unfinished)?));
        for file in files {
            add(&mut zw, file, file.parent().unwrap_or(Path::new("/")), zip::CompressionMethod::Stored)?;
        }
        let file = zw.finish().map_err(|e| ServerError::exc(e.to_string()))?;
        file.into_inner().map_err(|e| ServerError::from(e.into_error()))?;
        Ok(std::fs::rename(&unfinished, destination)?)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&unfinished);
    })
}
