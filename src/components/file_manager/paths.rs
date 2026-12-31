// What the roots and their files may be used for, and the listings made of it
//
// The file manager changes these rarely and shares them as an Arc, so a
// listing or an archive reads the disk on a thread of its own while the
// server goes on.

use super::*;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

#[derive(Clone, Default)]
pub struct PathRules {
    /// name -> (path, may be read)
    pub(super) reserved: IndexMap<String, (PathBuf, bool)>,
    /// the roots that may be written
    pub(super) full_access: IndexSet<String>,
    /// root -> path
    pub(super) roots: IndexMap<String, String>,
}

/// What holds for every entry of one folder that isn't a link
struct FolderRules {
    git: bool,
    /// what the reserved paths holding the folder leave: "" or "r"
    above: Option<&'static str>,
    /// the reserved entries of the folder itself, and whether they may be read
    named: HashMap<OsString, bool>,
    base: &'static str,
}

impl FolderRules {
    fn permissions(&self, name: &OsStr) -> &'static str {
        let named = self.named.get(name);
        if self.git || name == ".git" || self.above == Some("") || named == Some(&false) {
            ""
        } else if self.above.is_some() || named.is_some() {
            "r"
        } else {
            self.base
        }
    }
}

fn info_map(meta: &std::fs::Metadata, permissions: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("modified".into(), utils::float_value(st_mtime(meta)));
    m.insert("size".into(), json!(meta.len()));
    m.insert("permissions".into(), json!(permissions));
    m
}

/// Whether path is folder or lies below it, both absolute and normalized
pub(super) fn is_inside(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || folder.ends_with('/'))
}

/// Whether filename is a file below folder, last modified at the time given
pub fn file_exists(folder: &str, filename: &str, modified: Option<f64>) -> bool {
    if folder.is_empty() {
        return false;
    }
    match (std::fs::metadata(Path::new(folder).join(filename)), modified) {
        (Ok(m), Some(t)) => m.is_file() && is_close(st_mtime(&m), t),
        (Ok(m), None) => m.is_file(),
        (Err(_), _) => false,
    }
}

impl PathRules {
    fn writable(&self, root: &str) -> bool {
        self.full_access.contains(root)
    }

    /// A request's "<root>/<path>" as (root, absolute path)
    pub fn convert_request_path(&self, request_path: &str) -> Result<(String, String), ServerError> {
        let norm = os_normpath(request_path);
        let (root, rest) = match norm.trim_matches('/').split_once('/') {
            Some((root, rest)) => (root.to_string(), Some(rest.to_string())),
            None => (norm.trim_matches('/').to_string(), None),
        };
        let root_path = self.roots.get(&root).ok_or_else(|| ServerError::bad(format!("Invalid root path ({})", root)))?;
        let Some(rest) = rest else { return Ok((root, root_path.clone())) };
        let dest = abspath(&path_join(root_path, &rest));
        if !is_inside(&dest, root_path) {
            return Err(ServerError::bad(format!("Invalid path request, '{}'' is outside root '{}'", request_path, root)));
        }
        Ok((root, dest))
    }

    /// Err(403) for a path that is reserved
    pub fn check_reserved_path(&self, req_path: &str, need_write: bool) -> Result<(), ServerError> {
        let rp = utils::resolve_path(&utils::expand_user(req_path));
        if rp.components().any(|c| c.as_os_str() == ".git") {
            return Err(ServerError::new("Access to .git folders is forbidden", 403));
        }
        for (name, (res_path, can_read)) in &self.reserved {
            if rp.starts_with(res_path) && (need_write || !can_read) {
                let fname = rp.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                return Err(ServerError::new(format!("Access to file {} forbidden by reserved path '{}'", fname, name), 403));
            }
        }
        Ok(())
    }

    pub fn is_reserved_path(&self, req_path: &str, need_write: bool) -> bool {
        self.check_reserved_path(req_path, need_write).is_err()
    }

    pub fn get_path_info(&self, path: &str, root: &str) -> std::io::Result<Map<String, Value>> {
        let p = Path::new(path);
        let real = utils::resolve_path(p);
        let meta = std::fs::metadata(p)?;
        if real.components().any(|c| c.as_os_str() == ".git") {
            return Ok(info_map(&meta, ""));
        }
        let mut perm = if !self.writable(root) || (p.is_symlink() && meta.is_file()) { "r" } else { "rw" };
        for (res_path, can_read) in self.reserved.values() {
            if real.starts_with(res_path) {
                if !can_read {
                    perm = "";
                    break;
                }
                perm = "r";
            }
        }
        Ok(info_map(&meta, perm))
    }

    fn folder(&self, dir: &str, root: &str) -> FolderRules {
        let real = utils::resolve_path(Path::new(dir));
        let mut rules = FolderRules {
            git: real.components().any(|c| c.as_os_str() == ".git"),
            above: None,
            named: HashMap::new(),
            base: if self.writable(root) { "rw" } else { "r" },
        };
        for (res_path, can_read) in self.reserved.values() {
            if real.starts_with(res_path) {
                let left = if *can_read { "r" } else { "" };
                rules.above = Some(if rules.above == Some("") { "" } else { left });
            } else if res_path.parent() == Some(&real) {
                let name = res_path.file_name().unwrap_or_default().to_os_string();
                let readable = rules.named.get(&name).copied().unwrap_or(true) && *can_read;
                rules.named.insert(name, readable);
            }
        }
        rules
    }

    /// The folder's entries: (name, its stat, its path info). Gone or dangling ones are left out
    fn entries(&self, dir: &str, root: &str) -> std::io::Result<Vec<(String, std::fs::Metadata, Map<String, Value>)>> {
        let rules = self.folder(dir, root);
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir)?.flatten() {
            let Ok(kind) = e.file_type() else { continue };
            if e.file_name().as_encoded_bytes().starts_with(PARTIAL_PREFIX.as_bytes()) {
                continue;
            }
            // a link is followed, and checked where it leads
            let (meta, info) = if kind.is_symlink() {
                let path = e.path();
                let Ok(meta) = std::fs::metadata(&path) else { continue };
                let Ok(info) = self.get_path_info(&path.to_string_lossy(), root) else { continue };
                (meta, info)
            } else {
                let Ok(meta) = e.metadata() else { continue };
                let info = info_map(&meta, rules.permissions(&e.file_name()));
                (meta, info)
            };
            out.push((e.file_name().to_string_lossy().to_string(), meta, info));
        }
        Ok(out)
    }

    pub fn list_directory(&self, path: &str, root: &str, metadata: Option<&MetadataMap>) -> Result<Map<String, Value>, ServerError> {
        if !Path::new(path).is_dir() {
            return Err(ServerError::bad(format!("Directory does not exist ({})", path)));
        }
        self.check_reserved_path(path, false)?;
        let rel_dir = self.roots.get(root).map(|r| relpath(path, r)).filter(|r| r != ".").unwrap_or_default();
        let (mut dirs, mut files) = (Vec::new(), Vec::new());
        for (name, meta, mut info) in self.entries(path, root)? {
            if meta.is_dir() {
                info.insert("dirname".into(), json!(name));
                dirs.push(Value::Object(info));
            } else if meta.is_file() {
                info.insert("filename".into(), json!(name));
                if let Some(metadata) = metadata.filter(|_| root == "gcodes" && is_gcode(&name)) {
                    if let Some(Value::Object(md)) = metadata.get(&path_join(&rel_dir, &name)).map(|m| &**m) {
                        info.extend(md.iter().map(|(k, v)| (k.clone(), v.clone())));
                    }
                }
                files.push(Value::Object(info));
            }
        }
        let mut out = Map::new();
        out.insert("dirs".into(), Value::Array(dirs));
        out.insert("files".into(), Value::Array(files));
        out.insert("disk_usage".into(), disk_usage(path));
        out.insert("root_info".into(), json!({"name": root, "permissions": if self.writable(root) { "rw" } else { "r" }}));
        Ok(out)
    }

    /// The files below a root as a mapping of relative paths to path info
    pub fn get_file_list(&self, root: &str) -> Result<IndexMap<String, Map<String, Value>>, ServerError> {
        let path = match self.roots.get(root) {
            Some(p) if Path::new(p).is_dir() => p,
            other => {
                let path = other.map(|p| p.as_str()).unwrap_or("None");
                let msg = format!("Failed to build file list, invalid path: {}: {}", root, path);
                log::info!("{}", msg);
                return Err(ServerError::bad(msg));
            }
        };
        log::info!("Updating File List <{}>...", root);
        let top = std::fs::metadata(path)?;
        let mut visited = std::collections::HashSet::from([(top.dev(), top.ino())]);
        let mut filelist = IndexMap::new();
        // os.walk: each folder's files, then its folders depth first, both in
        // the order the folder has them. (path, path below the root)
        let mut stack = vec![(path.clone(), String::new())];
        while let Some((dir, rel)) = stack.pop() {
            let Ok(entries) = self.entries(&dir, root) else { continue };
            let mut below = Vec::new();
            for (name, meta, info) in entries {
                if meta.is_dir() {
                    let full = path_join(&dir, &name);
                    if visited.insert((meta.dev(), meta.ino())) && !self.is_reserved_path(&full, false) {
                        below.push((full, path_join(&rel, &name)));
                    }
                } else if root != "gcodes" || is_gcode(&name) {
                    filelist.insert(path_join(&rel, &name), info);
                }
            }
            stack.extend(below.into_iter().rev());
        }
        Ok(filelist)
    }

    pub fn get_file_list_formatted(&self, root: &str) -> Result<Vec<Value>, ServerError> {
        let mut list: Vec<(String, String, Map<String, Value>)> =
            self.get_file_list(root)?.into_iter().map(|(n, info)| (n.to_lowercase(), n, info)).collect();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(list
            .into_iter()
            .map(|(_, name, info)| {
                let mut m = Map::new();
                m.insert("path".into(), json!(name));
                m.extend(info);
                Value::Object(m)
            })
            .collect())
    }
}

fn is_gcode(name: &str) -> bool {
    VALID_GCODE_EXTS.contains(&utils::splitext_ext(name).to_lowercase().as_str())
}

/// One root's file lists. Requests that arrive while the folders are being
/// read share the next reading, which sees everything done before them
#[derive(Default)]
pub(super) struct SharedList {
    reading: tokio::sync::Mutex<()>,
    /// how many readings have begun
    begun: Cell<u64>,
    waiting: Cell<usize>,
    /// the last reading and its number, kept while a request waits for it
    last: RefCell<Option<(u64, Arc<Vec<Value>>)>>,
}

impl SharedList {
    pub async fn get(&self, rules: Arc<PathRules>, root: String) -> Result<Vec<Value>, ServerError> {
        struct Waiting<'a>(&'a SharedList);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.waiting.set(self.0.waiting.get() - 1);
                if self.0.waiting.get() == 0 {
                    self.0.last.borrow_mut().take();
                }
            }
        }
        let arrived = self.begun.get();
        self.waiting.set(self.waiting.get() + 1);
        let _waiting = Waiting(self);
        let _reading = self.reading.lock().await;
        let last = self.last.borrow().as_ref().filter(|(n, _)| *n > arrived).map(|(_, l)| l.clone());
        let list = match last {
            Some(l) => l,
            None => {
                self.begun.set(self.begun.get() + 1);
                let list = Arc::new(blocking(move || rules.get_file_list_formatted(&root)).await?);
                *self.last.borrow_mut() = Some((self.begun.get(), list.clone()));
                list
            }
        };
        if self.waiting.get() == 1 {
            self.last.borrow_mut().take();
        }
        Ok(Arc::try_unwrap(list).unwrap_or_else(|l| (*l).clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("paths-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn rules(d: &Path) -> PathRules {
        let mut r = PathRules::default();
        for root in ["gcodes", "config"] {
            std::fs::create_dir_all(d.join(root)).unwrap();
            r.roots.insert(root.into(), d.join(root).to_string_lossy().to_string());
            r.full_access.insert(root.into());
        }
        r
    }

    // a root's own name at the start of another folder's isn't a way out
    #[test]
    fn a_request_stays_in_its_root() {
        let d = Dir::new();
        let r = rules(&d.0);
        assert!(r.convert_request_path("gcodes/a/../b.gcode").unwrap().1.ends_with("gcodes/b.gcode"));
        assert!(r.convert_request_path("gcodes/x/../../gcodes_old/x.gcode").is_err());
        // normalized first, this one names the root gcodes_old
        assert!(r.convert_request_path("gcodes/../gcodes_old/x.gcode").is_err());
        assert!(is_inside("/a/b", "/a/b") && is_inside("/a/b/c", "/a/b") && !is_inside("/a/bc", "/a/b"));
    }

    // the rules worked out for a folder give each entry what the check of its own path gives it
    #[test]
    fn listed_permissions_are_each_files_own() {
        let d = Dir::new();
        let mut r = rules(&d.0);
        let config = d.0.join("config");
        for p in ["printer.cfg", "secret", "read/a.cfg", "hidden/b.cfg", ".git/config"] {
            std::fs::create_dir_all(config.join(p).parent().unwrap()).unwrap();
            std::fs::write(config.join(p), "x").unwrap();
        }
        std::os::unix::fs::symlink(config.join("printer.cfg"), config.join("link.cfg")).unwrap();
        std::os::unix::fs::symlink(config.join("secret"), config.join("link-secret")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/x", config.join("dangling")).unwrap();
        let real = utils::resolve_path(&config);
        r.reserved.insert("secrets".into(), (real.join("secret"), false));
        r.reserved.insert("read".into(), (real.join("read"), true));
        r.reserved.insert("hidden".into(), (real.join("hidden"), false));
        for dir in ["", "read", "hidden", ".git"] {
            let dir = config.join(dir).to_string_lossy().to_string();
            let entries = r.entries(&dir, "config").unwrap();
            assert!(!entries.is_empty());
            for (name, _, info) in entries {
                assert_eq!(info, r.get_path_info(&path_join(&dir, &name), "config").unwrap(), "{dir}/{name}");
                assert_ne!(name, "dangling");
            }
        }
        let list = r.get_file_list("config").unwrap();
        let mut names: Vec<&str> = list.keys().map(|s| s.as_str()).collect();
        names.sort();
        assert_eq!(names, ["link-secret", "link.cfg", "printer.cfg", "read/a.cfg", "secret"]);
        assert_eq!(list["link-secret"]["permissions"], "");
        assert_eq!(list["link.cfg"]["permissions"], "r");
    }

    // three requests during one reading wait for one more, not three
    #[test]
    fn waiting_lists_share_a_reading() {
        let d = Dir::new();
        let r = Arc::new(rules(&d.0));
        std::fs::write(d.0.join("gcodes/a.gcode"), "x").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let shared = SharedList::default();
            let get = || shared.get(r.clone(), "gcodes".into());
            // read by another thread, so this one is free meanwhile
            let mut first = std::pin::pin!(get());
            assert!(futures::poll!(first.as_mut()).is_pending());
            assert_eq!(first.await.unwrap().len(), 1);
            shared.begun.set(0);
            let lists = futures::future::join_all((0..4).map(|_| get())).await;
            assert_eq!(shared.begun.get(), 2);
            assert!(lists.iter().all(|l| l.as_ref().unwrap().len() == 1));
            assert!(shared.last.borrow().is_none());
            std::fs::write(d.0.join("gcodes/b.gcode"), "x").unwrap();
            assert_eq!(get().await.unwrap().len(), 2);
        });
    }
}
