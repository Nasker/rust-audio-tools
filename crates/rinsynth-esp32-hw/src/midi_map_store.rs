//! Shared SPIFFS-backed MIDI layouts. HTTP requests publish tables immediately;
//! the Core-0 worker handles flash writes after a quiet window.

use esp_idf_hal::{cpu::Core, task::thread::ThreadSpawnConfiguration};
use rinsynth_fw::{
    control,
    midi_map::{self, MidiMapTable},
};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::CStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const ROOT: &str = "/spiffs";
const ACTIVE_FILE: &str = "/spiffs/mm_active.txt";
const MAX_PENDING: usize = 32;

#[derive(Clone)]
enum SaveOp {
    SetActive(String),
    Write { name: String, json: String },
    Delete { name: String, clear_active: bool },
}

struct StoreState {
    active_name: String,
    table: MidiMapTable,
    pending: VecDeque<SaveOp>,
    in_flight: Option<SaveOp>,
}

static STORE: Mutex<StoreState> = Mutex::new(StoreState {
    active_name: String::new(),
    table: MidiMapTable::new(),
    pending: VecDeque::new(),
    in_flight: None,
});
static FLASH: Mutex<()> = Mutex::new(());

pub(crate) fn flash_guard() -> MutexGuard<'static, ()> {
    FLASH.lock().unwrap_or_else(|e| e.into_inner())
}

fn store() -> MutexGuard<'static, StoreState> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

fn safe_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 20 && name.chars().all(safe_char)
}

fn sanitize(name: &str) -> Result<String, &'static str> {
    let name: String = name.chars().filter(|c| safe_char(*c)).take(20).collect();
    if name.is_empty() {
        Err("missing layout name")
    } else {
        Ok(name)
    }
}

fn layout_path(name: &str) -> PathBuf {
    Path::new(ROOT).join(format!("mm_{name}.json"))
}

fn staging_path(path: &Path, ext: &str) -> PathBuf {
    // SPIFFS permits only 31 bytes including the leading slash. Replace
    // .json rather than appending to it so 20-character names fit.
    if path == Path::new(ACTIVE_FILE) {
        path.with_extension(format!("txt.{ext}"))
    } else {
        path.with_extension(ext)
    }
}

fn read_text(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => fs::read_to_string(staging_path(path, "bak")),
        result => result,
    }
}

fn write_atomic(path: &Path, data: &str) -> io::Result<()> {
    let temp = staging_path(path, "tmp");
    fs::write(&temp, data)?;
    if let Err(err) = fs::rename(&temp, path) {
        if !path.exists() {
            return Err(err);
        }
        // SPIFFS rename refuses an existing destination. Retain the old
        // file as a readable backup until the completed temp is installed.
        let backup = staging_path(path, "bak");
        remove_if_present(&backup)?;
        fs::rename(path, &backup)?;
        if let Err(err) = fs::rename(&temp, path) {
            let _ = fs::rename(&backup, path);
            return Err(err);
        }
    }
    remove_if_present(&staging_path(path, "bak"))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn spawn_core0(
    name: &'static CStr,
    stack: usize,
    worker: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    let previous = ThreadSpawnConfiguration::get().unwrap_or_default();
    ThreadSpawnConfiguration {
        name: Some(name),
        pin_to_core: Some(Core::Core0),
        stack_size: stack,
        ..Default::default()
    }
    .set()
    .map_err(io::Error::other)?;
    let result = thread::Builder::new()
        .name(name.to_string_lossy().into_owned())
        .stack_size(stack)
        .spawn(worker)
        .map(|_| ());
    if let Err(e) = previous.set() {
        log::warn!("midi map: could not restore thread config: {e}");
    }
    result
}

pub fn load_boot_layout() {
    let loaded = read_text(Path::new(ACTIVE_FILE)).ok().and_then(|name| {
        let name = name.trim();
        if !valid_name(name) {
            return None;
        }
        let json = read_text(&layout_path(name)).ok()?;
        Some((name.to_owned(), midi_map::from_json(&json)?))
    });
    if let Some((name, table)) = loaded {
        let mut s = store();
        s.active_name = name;
        s.table = table;
        midi_map::set_active_table(table);
    }

    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if let Err(e) = spawn_core0(c"mm-save", 8192, save_worker) {
            log::warn!("midi map: could not start save worker: {e}");
        }
    });
}

fn layouts(s: &StoreState) -> Vec<String> {
    let mut names = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(ROOT) {
        for entry in entries.flatten() {
            let file = entry.file_name();
            if let Some(name) = file
                .to_str()
                .and_then(|f| f.strip_prefix("mm_"))
                .and_then(|f| f.strip_suffix(".json").or_else(|| f.strip_suffix(".bak")))
                .filter(|name| valid_name(name))
            {
                names.insert(name.to_owned());
            }
        }
    }
    for op in s.in_flight.iter().chain(&s.pending) {
        match op {
            SaveOp::Write { name, .. } => {
                names.insert(name.clone());
            }
            SaveOp::Delete { name, .. } => {
                names.remove(name);
            }
            SaveOp::SetActive(_) => {}
        }
    }
    names.into_iter().collect()
}

pub fn list_layouts() -> Vec<String> {
    layouts(&store())
}

pub fn state_json() -> String {
    let (active, table) = {
        let s = store();
        (s.active_name.clone(), s.table)
    };
    let names = list_layouts()
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(",");
    let table = midi_map::to_json(&table);
    format!(
        "{{\"active\":\"{active}\",\"layouts\":[{names}],\"learning\":{},{}",
        midi_map::is_learning(),
        &table[1..]
    )
}

pub fn update_live(json: &str) -> Result<usize, &'static str> {
    let table = midi_map::from_json(json).ok_or("invalid MIDI map")?;
    let mut s = store();
    s.table = table;
    midi_map::set_active_table(table);
    Ok(table.slice().len())
}

pub fn clear_live() {
    let table = MidiMapTable::new();
    let mut s = store();
    s.table = table;
    midi_map::set_active_table(table);
}

fn enqueue(s: &mut StoreState, op: SaveOp) -> Result<(), &'static str> {
    if s.pending.len() >= MAX_PENDING {
        return Err("MIDI map save queue full");
    }
    s.pending.push_back(op);
    Ok(())
}

pub fn load_layout(name: &str) -> Result<String, &'static str> {
    let name = sanitize(name)?;
    {
        let mut s = store();
        let pending = s
            .pending
            .iter()
            .rev()
            .chain(s.in_flight.iter())
            .find_map(|op| match op {
                SaveOp::Write { name: n, json } if *n == name => Some(Ok(json.clone())),
                SaveOp::Delete { name: n, .. } if *n == name => Some(Err("layout not found")),
                _ => None,
            });
        let json = pending
            .unwrap_or_else(|| read_text(&layout_path(&name)).map_err(|_| "layout not found"))?;
        let table = midi_map::from_json(&json).ok_or("invalid MIDI map")?;
        enqueue(&mut s, SaveOp::SetActive(name.clone()))?;
        s.active_name = name;
        s.table = table;
        midi_map::set_active_table(table);
    }
    Ok(state_json())
}

pub fn save_layout(name: &str) -> Result<String, &'static str> {
    let name = sanitize(name)?;
    {
        let mut s = store();
        let json = midi_map::to_json(&s.table);
        enqueue(
            &mut s,
            SaveOp::Write {
                name: name.clone(),
                json,
            },
        )?;
        s.active_name = name;
    }
    Ok(state_json())
}

pub fn delete_layout(name: &str) -> Result<String, &'static str> {
    let name = sanitize(name)?;
    {
        let mut s = store();
        let clear_active = s.active_name == name;
        enqueue(&mut s, SaveOp::Delete { name, clear_active })?;
        if clear_active {
            s.active_name.clear();
        }
    }
    Ok(state_json())
}

fn wait_until_quiet() {
    let start = Instant::now();
    let mut quiet_since = None;
    loop {
        let now = Instant::now();
        if control::active_voices() == 0 {
            quiet_since.get_or_insert(now);
        } else {
            quiet_since = None;
        }
        if !crate::ota::is_active()
            && (now.duration_since(start) >= Duration::from_secs(15)
                || quiet_since.is_some_and(|t| now.duration_since(t) >= Duration::from_secs(1)))
        {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn save_worker() {
    loop {
        let op = {
            let mut s = store();
            let op = s.pending.pop_front();
            s.in_flight = op.clone();
            op
        };
        let Some(op) = op else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        loop {
            wait_until_quiet();
            let _flash = flash_guard();
            if crate::ota::is_active() {
                continue;
            }
            if let Err(e) = persist(op) {
                log::warn!("midi map: save failed: {e}");
            }
            break;
        }
        store().in_flight = None;
    }
}

fn persist(op: SaveOp) -> io::Result<()> {
    let active = Path::new(ACTIVE_FILE);
    match op {
        SaveOp::SetActive(name) => write_atomic(active, &name),
        SaveOp::Write { name, json } => {
            write_atomic(&layout_path(&name), &json)?;
            write_atomic(active, &name)
        }
        SaveOp::Delete { name, clear_active } => {
            let path = layout_path(&name);
            remove_if_present(&staging_path(&path, "bak"))?;
            remove_if_present(&path)?;
            if clear_active {
                write_atomic(active, "")?;
            }
            Ok(())
        }
    }
}
