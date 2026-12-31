// Streaming multipart file upload (FileUploadHandler from moonraker/components/application.py)

use super::FileManager;
use crate::common::UserInfo;
use crate::components::application::{HttpError, HttpRequest};
use bytes::Bytes;
use futures::StreamExt;
use hyper::body::Incoming;
use hyper::Request;
use serde_json::{json, Map, Value};
use sha2::Digest;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The most a form field other than the file may hold
const MAX_FIELD: usize = 64 * 1024;

/// The upload's temporary file, removed when the request ends unless it was moved
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Writes what arrives (blocking) and gives its SHA-256, once all of it is in the file
fn write_file(path: &Path, mut chunks: tokio::sync::mpsc::Receiver<Bytes>) -> std::io::Result<String> {
    let mut file = std::fs::File::create(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut size = 0;
    while let Some(chunk) = chunks.blocking_recv() {
        hasher.update(&chunk);
        file.write_all(&chunk)?;
        size += chunk.len() as u64;
    }
    let stored = file.metadata()?.len();
    if stored != size {
        return Err(std::io::Error::other(format!("{} of {} bytes were stored", stored, size)));
    }
    Ok(hex::encode(hasher.finalize()))
}

pub async fn process_upload(
    req: Request<Incoming>,
    info: &HttpRequest,
    fm: &Rc<FileManager>,
    max_upload_size: u64,
    user: Option<UserInfo>,
) -> Result<Value, HttpError> {
    let parse_error = |e: &dyn std::fmt::Display| {
        log::error!("Chunk Parsing Error\n{}", e);
        HttpError::new(500)
    };
    let ctype = info.header("Content-Type").unwrap_or_default();
    let tmp = TempFile(PathBuf::from(fm.gen_temp_upload_path()));
    let boundary = multer::parse_boundary(&ctype).map_err(|_| parse_error(&"invalid multipart boundary"))?;
    let body = req.into_body();
    let stream = http_body_util::BodyStream::new(body).filter_map(|frame| async move {
        match frame {
            Ok(f) => f.into_data().ok().map(Ok::<_, std::io::Error>),
            Err(e) => Some(Err(std::io::Error::other(e))),
        }
    });
    let constraints = multer::Constraints::new().size_limit(multer::SizeLimit::new().whole_stream(max_upload_size));
    let mut multipart = multer::Multipart::with_constraints(stream, boundary, constraints);
    let mut values: Map<String, Value> = Map::new();
    let mut fields: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
    let mut mp_filename: Option<String> = None;
    let mut calc = String::new();
    while let Some(mut field) = multipart.next_field().await.map_err(|e| parse_error(&e))? {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" {
            mp_filename = field.file_name().map(String::from);
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let path = tmp.0.clone();
            let writer = tokio::task::spawn_blocking(move || write_file(&path, rx));
            let mut received = Ok(());
            loop {
                match field.chunk().await {
                    Ok(None) => break,
                    Ok(Some(chunk)) => {
                        if tx.send(chunk).await.is_err() {
                            // the writer gave up, and says why
                            break;
                        }
                    }
                    Err(e) => {
                        received = Err(parse_error(&e));
                        break;
                    }
                }
            }
            drop(tx);
            let written = writer.await.unwrap_or_else(|e| Err(std::io::Error::other(e)));
            received?;
            calc = written.map_err(|e| {
                log::error!("Upload Write Error\n{}", e);
                HttpError::new(500)
            })?;
            continue;
        }
        // unregistered fields are discarded
        let keep = ["root", "print", "path", "checksum", "plateindex"].contains(&name.as_str());
        let mut data = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|e| parse_error(&e))? {
            if keep && data.len() + chunk.len() > MAX_FIELD {
                return Err(parse_error(&format!("form field '{}' is too long", name)));
            } else if keep {
                data.extend_from_slice(&chunk);
            }
        }
        if keep {
            fields.insert(name, data);
        }
    }
    if let Some(chk) = fields.remove("checksum").filter(|c| !c.is_empty()) {
        let recd = String::from_utf8_lossy(&chk).to_lowercase();
        if calc != recd {
            log::info!("File checksum mismatch: expected {}, calculated {}", recd, calc);
            return Err(HttpError::new(422));
        }
    }
    let fname = match mp_filename {
        Some(f) if !f.trim().is_empty() => f,
        _ => return Err(HttpError::new(400)),
    };
    for key in ["root", "print", "path", "plateindex"] {
        if let Some(v) = fields.get(key).filter(|v| !v.is_empty()) {
            values.insert(key.into(), json!(String::from_utf8_lossy(v)));
        }
    }
    values.insert("filename".into(), json!(fname));
    values.insert("tmp_file_path".into(), json!(tmp.0.to_string_lossy()));
    let mut dbg = String::from("\nFile Upload Arguments:");
    for (k, v) in &values {
        dbg.push_str(&format!("\n{}: {}", k, crate::pyfmt::py_str(v)));
    }
    dbg.push_str(&format!("\nChecksum: {}", calc));
    log::debug!("{}", dbg);
    log::info!("Processing Uploaded File: {}", fname);
    fm.finalize_upload(values, user).await.map_err(|e| HttpError::std_from(&e))
}
