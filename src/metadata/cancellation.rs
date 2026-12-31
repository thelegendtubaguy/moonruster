// Port of the preprocess_cancellation package (v0.2.1, which reports itself
// as v0.2.0) used by moonraker's metadata parser to add EXCLUDE_OBJECT
// markers.  Moonraker does not install shapely, so object hulls are the
// bounding boxes of SimpleHullTracker.
//
// Errors carry the message of the python exception the original raises,
// in which case moonraker leaves the file untouched.

//
// The file is read twice, a line at a time, and never held in memory: a print
// file can be larger than the printer's free memory.

use crate::pycompat::pyfmt::{py_float, py_float_repr, py_int, py_repr};
use indexmap::IndexMap;
use serde_json::Value;
use std::io::{BufRead, Write};

const HEADER_MARKER: &str = "; Pre-Processed for Cancel-Object support by preprocess_cancellation v0.2.0\n";

type Res<T> = Result<T, String>;

/// M486 T<count> makes that many objects before any is printed
const MAX_OBJECTS: i64 = 100_000;

#[derive(Default)]
struct Hull {
    xmin: f64,
    ymin: f64,
    xmax: f64,
    ymax: f64,
    count: usize,
    xsum: f64,
    ysum: f64,
}

impl Hull {
    fn new() -> Self {
        Hull { xmin: 999999.0, ymin: 999999.0, xmax: -999999.0, ymax: -999999.0, ..Default::default() }
    }
    fn add_point(&mut self, x: f64, y: f64) {
        self.xsum += x;
        self.ysum += y;
        self.count += 1;
        if x < self.xmin {
            self.xmin = x;
        }
        if y < self.ymin {
            self.ymin = y;
        }
        if x > self.xmax {
            self.xmax = x;
        }
        if y > self.ymax {
            self.ymax = y;
        }
    }
    fn center(&self) -> Option<(f64, f64)> {
        if self.count == 0 {
            return None;
        }
        Some((self.xsum / self.count as f64, self.ysum / self.count as f64))
    }
    fn exterior(&self) -> Option<[(f64, f64); 4]> {
        if self.count == 0 {
            return None;
        }
        Some([(self.xmin, self.ymin), (self.xmin, self.ymax), (self.xmax, self.ymax), (self.xmax, self.ymin)])
    }
}

struct Known {
    name: String,
    hull: Hull,
}

/// json.dumps() of a float
fn json_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else {
        py_float_repr(f)
    }
}

/// "{:0.3f}".format(f)
fn fmt3(f: f64) -> String {
    if f.is_nan() {
        "nan".into()
    } else {
        format!("{:.3}", f)
    }
}

fn define_object(out: &mut String, name: &str, hull: &Hull) {
    out.push_str(&format!("EXCLUDE_OBJECT_DEFINE NAME={}", name));
    if let Some((x, y)) = hull.center() {
        out.push_str(&format!(" CENTER={},{}", fmt3(x), fmt3(y)));
    }
    if let Some(poly) = hull.exterior() {
        let pts: Vec<String> = poly.iter().map(|(x, y)| format!("[{},{}]", json_float(*x), json_float(*y))).collect();
        out.push_str(&format!(" POLYGON=[{}]", pts.join(",")));
    }
    out.push('\n');
}

fn header(out: &mut String, count: usize) {
    out.push_str("\n\n");
    out.push_str(HEADER_MARKER);
    out.push_str(&format!("; {} known objects\n", count));
}

/// re.sub(r"\W+", "_", id).strip("_")
fn clean_id(id: &str) -> String {
    let re = crate::pycompat::re::compile(r"\W+");
    re.replace_all(id, "_").trim_matches('_').to_string()
}

/// parse_gcode(): command and parameters of a gcode line
fn parse_gcode(line: &str) -> Res<IndexMap<String, String>> {
    let code = line.split(';').next().unwrap_or("");
    let mut parts = code.split_whitespace();
    if parts.next().is_none() {
        return Err("not enough values to unpack (expected at least 1, got 0)".into());
    }
    let mut params = IndexMap::new();
    for p in parts {
        if p.contains('=') {
            // dict(zip(param.split("=", 1))) builds 1-tuples
            return Err("dictionary update sequence element #0 has length 1; 2 is required".into());
        }
        let mut chars = p.chars();
        let first = chars.next().unwrap();
        params.insert(first.to_uppercase().collect(), chars.as_str().to_string());
    }
    Ok(params)
}

fn to_float(s: &str) -> Res<f64> {
    py_float(s).ok_or_else(|| format!("could not convert string to float: {}", py_repr(&Value::String(s.into()))))
}

fn key_error(k: &str) -> String {
    py_repr(&Value::String(k.into()))
}

/// The hull tracking shared by all processors
fn track(hull: &mut Hull, line: &str) -> Res<()> {
    if !line.trim_start().starts_with(['g', 'G']) {
        return Ok(());
    }
    let params = parse_gcode(line)?;
    let e = match params.get("E") {
        Some(v) => to_float(v)?,
        None => -1.0,
    };
    if e > 0.0 && params.contains_key("X") && params.contains_key("Y") {
        let x = to_float(&params["X"])?;
        let y = to_float(&params["Y"])?;
        hull.add_point(x, y);
    }
    Ok(())
}

fn is_code_line(line: &str) -> bool {
    !line.trim().is_empty() && !line.starts_with(';')
}

/// line.split(sep)[1]
fn split_second<'a>(line: &'a str, sep: &str) -> Res<&'a str> {
    line.split(sep).nth(1).ok_or_else(|| "list index out of range".to_string())
}

/// A line longer than this isn't G-code
const MAX_LINE: usize = 4 * 1024 * 1024;

/// A file's lines as python's open(path, 'r') gives them: strict utf-8 and
/// universal newlines, each with its "\n"
pub struct Lines<R> {
    input: R,
    raw: Vec<u8>,
    /// what was read with its newlines made "\n", and how far it was given out
    text: String,
    given: usize,
    offset: usize,
}

impl<R: BufRead> Lines<R> {
    pub fn new(input: R) -> Self {
        Lines { input, raw: Vec::new(), text: String::new(), given: 0, offset: 0 }
    }

    pub fn next_line(&mut self) -> Res<Option<&str>> {
        if self.given == self.text.len() && !self.fill()? {
            return Ok(None);
        }
        let start = self.given;
        self.given = self.text[start..].find('\n').map_or(self.text.len(), |i| start + i + 1);
        Ok(Some(&self.text[start..self.given]))
    }

    fn fill(&mut self) -> Res<bool> {
        self.raw.clear();
        self.text.clear();
        self.given = 0;
        let n = std::io::Read::take(&mut self.input, MAX_LINE as u64).read_until(b'\n', &mut self.raw).map_err(|e| e.to_string())?;
        if n == MAX_LINE && self.raw.last() != Some(&b'\n') {
            return Err(format!("a line at position {} is too long", self.offset));
        }
        let text = std::str::from_utf8(&self.raw).map_err(|e| {
            let pos = e.valid_up_to();
            format!("'utf-8' codec can't decode byte {:#04x} in position {}: invalid start byte", self.raw[pos], self.offset + pos)
        })?;
        if self.raw.contains(&b'\r') {
            self.text = text.replace("\r\n", "\n").replace('\r', "\n");
        } else {
            self.text.push_str(text);
        }
        self.offset += n;
        Ok(n > 0)
    }
}

fn put(out: &mut dyn Write, text: &str) -> Res<()> {
    out.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

fn put_end(out: &mut dyn Write, name: &str) -> Res<()> {
    put(out, &format!("EXCLUDE_OBJECT_END NAME={}\n", name))
}

fn put_start(out: &mut dyn Write, name: &str) -> Res<()> {
    put(out, &format!("EXCLUDE_OBJECT_START NAME={}\n", name))
}

fn put_definitions<'a>(out: &mut dyn Write, count: usize, known: impl Iterator<Item = &'a Known>) -> Res<()> {
    let mut text = String::new();
    header(&mut text, count);
    known.for_each(|k| define_object(&mut text, &k.name, &k.hull));
    put(out, &text)
}

type Objects = IndexMap<String, Known>;

fn track_current(known: &mut Objects, current: &Option<String>, line: &str) -> Res<()> {
    match current.as_ref().and_then(|c| known.get_mut(c)) {
        Some(k) => track(&mut k.hull, line),
        None => Ok(()),
    }
}

/// Copies the comments the file begins with, the definitions, and the first
/// line of code
fn copy_to_code<R: BufRead>(lines: &mut Lines<R>, out: &mut dyn Write, known: &Objects) -> Res<()> {
    while let Some(line) = lines.next_line()? {
        if is_code_line(line) {
            put_definitions(out, known.len(), known.values())?;
            return put(out, line);
        }
        put(out, line)?;
    }
    Ok(())
}

/// Each processor reads the file to find the objects, and again to write it
/// with their markers
pub type Processor<R> = fn(Lines<R>, Lines<R>, &mut dyn Write) -> Res<()>;

pub fn preprocess_m486<R: BufRead>(mut first: Lines<R>, mut second: Lines<R>, out: &mut dyn Write) -> Res<()> {
    let mut known = Objects::new();
    let mut current: Option<String> = None;
    while let Some(line) = first.next_line()? {
        if line.starts_with("M486") {
            let params = parse_gcode(line)?;
            if let Some(t) = params.get("T") {
                let n = py_int(t).ok_or_else(|| format!("invalid literal for int() with base 10: {}", py_repr(&Value::String(t.clone()))))?;
                if n > MAX_OBJECTS {
                    return Err(format!("{} objects", n));
                }
                for i in -1..n {
                    known.insert(i.to_string(), Known { name: i.to_string(), hull: Hull::new() });
                }
            } else if let Some(s) = params.get("S") {
                if !known.contains_key(s) {
                    return Err(key_error(s));
                }
                current = Some(s.clone());
            }
        }
        track_current(&mut known, &current, line)?;
    }
    let mut cur_obj: Option<String> = None;
    while let Some(line) = second.next_line()? {
        if line.to_uppercase().starts_with("M486") {
            let params = parse_gcode(line)?;
            if params.contains_key("T") {
                put_definitions(out, known.len(), known.values().filter(|k| k.name != "-1"))?;
            }
            if let Some(s) = params.get("S") {
                if let Some(c) = cur_obj.take() {
                    put_end(out, &c)?;
                }
                if s != "-1" {
                    let k = known.get(s).ok_or_else(|| key_error(s))?;
                    put_start(out, &k.name)?;
                    cur_obj = Some(k.name.clone());
                }
            }
            put(out, "; ")?;
        }
        put(out, line)?;
    }
    Ok(())
}

pub fn preprocess_cura<R: BufRead>(mut first: Lines<R>, mut second: Lines<R>, out: &mut dyn Write) -> Res<()> {
    let mut known = Objects::new();
    let mut current: Option<String> = None;
    let mut last_time_elapsed: Option<String> = None;
    while let Some(line) = first.next_line()? {
        if let Some(rest) = line.strip_prefix(";MESH:") {
            let name = rest.trim();
            if name == "NONMESH" {
                continue;
            }
            if !known.contains_key(name) {
                known.insert(name.to_string(), Known { name: clean_id(name), hull: Hull::new() });
            }
            current = Some(name.to_string());
        }
        track_current(&mut known, &current, line)?;
        if line.starts_with(";TIME_ELAPSED:") {
            last_time_elapsed = Some(line.to_string());
        }
    }
    copy_to_code(&mut second, out, &known)?;
    let mut cur_obj: Option<String> = None;
    while let Some(line) = second.next_line()? {
        put(out, line)?;
        if let Some(rest) = line.strip_prefix(";MESH:") {
            if let Some(c) = cur_obj.take() {
                put_end(out, &c)?;
            }
            let mesh = rest.trim();
            if mesh == "NONMESH" {
                continue;
            }
            let k = known.get(mesh).ok_or_else(|| key_error(mesh))?;
            put_start(out, &k.name)?;
            cur_obj = Some(k.name.clone());
        }
        if Some(line) == last_time_elapsed.as_deref() {
            if let Some(c) = cur_obj.take() {
                put_end(out, &c)?;
            }
        }
    }
    cur_obj.map_or(Ok(()), |c| put_end(out, &c))
}

pub fn preprocess_slicer<R: BufRead>(mut first: Lines<R>, mut second: Lines<R>, out: &mut dyn Write) -> Res<()> {
    let mut known = Objects::new();
    let mut current: Option<String> = None;
    while let Some(line) = first.next_line()? {
        if line.starts_with("; printing object ") {
            let id = split_second(line, "printing object")?.trim();
            if !known.contains_key(id) {
                known.insert(id.to_string(), Known { name: clean_id(id), hull: Hull::new() });
            }
            current = Some(id.to_string());
        }
        if line.starts_with("; stop printing object ") {
            current = None;
        }
        track_current(&mut known, &current, line)?;
    }
    copy_to_code(&mut second, out, &known)?;
    while let Some(line) = second.next_line()? {
        put(out, line)?;
        let marker = if line.starts_with("; printing object ") {
            put_start
        } else if line.starts_with("; stop printing object ") {
            put_end
        } else {
            continue;
        };
        let id = split_second(line, "printing object")?.trim();
        marker(out, &known.get(id).ok_or_else(|| key_error(id))?.name)?;
    }
    Ok(())
}

pub fn preprocess_ideamaker<R: BufRead>(mut first: Lines<R>, mut second: Lines<R>, out: &mut dyn Write) -> Res<()> {
    let mut known = Objects::new();
    let mut current: Option<String> = None;
    let mut total_num: Option<i64> = None;
    while let Some(line) = first.next_line()? {
        if line.starts_with(";TOTAL_NUM:") {
            let v = split_second(line, ":")?.trim();
            total_num = Some(py_int(v).ok_or_else(|| format!("invalid literal for int() with base 10: {}", py_repr(&Value::String(v.into()))))?);
        }
        if line.starts_with(";PRINTING:") {
            // a comment, so there is nothing of it to track
            let name = split_second(line, ":")?.trim().to_string();
            // next(infile)
            let id_line = first.next_line()?.ok_or_else(|| "generator raised StopIteration".to_string())?;
            if !id_line.starts_with(";PRINTING_ID:") {
                return Err(String::new());
            }
            let id = split_second(id_line, ":")?.trim();
            if id == "-1" {
                continue;
            }
            if !known.contains_key(id) {
                known.insert(id.to_string(), Known { name: clean_id(&name), hull: Hull::new() });
            }
            current = Some(id.to_string());
            continue;
        }
        track_current(&mut known, &current, line)?;
    }
    while let Some(line) = second.next_line()? {
        put(out, line)?;
        if is_code_line(line) {
            break;
        }
    }
    let total = total_num.ok_or_else(|| "cannot access local variable 'total_num' where it is not associated with a value".to_string())?;
    if total != known.len() as i64 {
        return Err(String::new());
    }
    put_definitions(out, known.len(), known.values())?;
    put(out, "\n\n")?;
    let mut cur_obj: Option<String> = None;
    while let Some(line) = second.next_line()? {
        put(out, line)?;
        if line.starts_with(";PRINTING_ID:") {
            let pid = split_second(line, ":")?.trim();
            if let Some(c) = cur_obj.take() {
                put_end(out, &c)?;
            }
            if pid == "-1" {
                continue;
            }
            let k = known.get(pid).ok_or_else(|| key_error(pid))?;
            put_start(out, &k.name)?;
            cur_obj = Some(k.name.clone());
        }
        if line == ";REMAINING_TIME: 0\n" {
            if let Some(c) = cur_obj.take() {
                put_end(out, &c)?;
            }
        }
    }
    cur_obj.map_or(Ok(()), |c| put_end(out, &c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run<'a>(process: Processor<&'a [u8]>, src: &'a str) -> Res<String> {
        let mut out = Vec::new();
        process(Lines::new(src.as_bytes()), Lines::new(src.as_bytes()), &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    // python's universal newlines, strict utf-8, and no line too long to hold
    #[test]
    fn lines_as_python() {
        let read = |src: &[u8]| -> Res<Vec<String>> {
            let mut lines = Lines::new(src);
            let mut out = Vec::new();
            while let Some(l) = lines.next_line()? {
                out.push(l.to_string());
            }
            Ok(out)
        };
        assert_eq!(read(b"a\r\nb\rc\n\n\r\nd").unwrap(), ["a\n", "b\n", "c\n", "\n", "\n", "d"]);
        assert!(read(b"").unwrap().is_empty());
        assert!(read(b"ok\nab\xff\n").unwrap_err().contains("0xff in position 5"));
        assert!(read(&vec![b'x'; MAX_LINE + 1]).is_err());
        assert!(run(preprocess_m486, "M486 T9999999999\n").is_err());
    }

    #[test]
    fn m486_markers() {
        let out = run(preprocess_m486, "M486 T1\nM486 S0\nG1 X1 Y2 E1\nM486 S-1\nG28\n").unwrap();
        let expected = "\n\n; Pre-Processed for Cancel-Object support by preprocess_cancellation v0.2.0\n; 2 known objects\n\
            EXCLUDE_OBJECT_DEFINE NAME=0 CENTER=1.000,2.000 POLYGON=[[1.0,2.0],[1.0,2.0],[1.0,2.0],[1.0,2.0]]\n; M486 T1\n\
            EXCLUDE_OBJECT_START NAME=0\n; M486 S0\nG1 X1 Y2 E1\nEXCLUDE_OBJECT_END NAME=0\n; M486 S-1\nG28\n";
        assert_eq!(out, expected);
    }

    #[test]
    fn slicer_markers() {
        let src = "; generated by PrusaSlicer 2.7.1\n\nG28\n; printing object cube.stl id:0 copy 0\nG1 X10 Y10 E1\nG1 X20.5 Y12 E1\n; stop printing object cube.stl id:0 copy 0\n";
        let out = run(preprocess_slicer, src).unwrap();
        assert!(out.contains("; 1 known objects\nEXCLUDE_OBJECT_DEFINE NAME=cube_stl_id_0_copy_0 CENTER=15.250,11.000 POLYGON=[[10.0,10.0],[10.0,12.0],[20.5,12.0],[20.5,10.0]]\nG28\n"));
        assert!(out.ends_with("; stop printing object cube.stl id:0 copy 0\nEXCLUDE_OBJECT_END NAME=cube_stl_id_0_copy_0\n"));
        // a KEY=value parameter on a tracked move raises in the original
        let bad = "; printing object a\nG1 X1 Y1 E1 FOO=1\n";
        assert!(run(preprocess_slicer, bad).is_err());
    }
}
