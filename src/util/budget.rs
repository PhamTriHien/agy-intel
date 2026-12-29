use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_MAX_CHARS: usize = 8200;
pub const MIN_MAX_CHARS: usize = 1000;
pub const MAX_MAX_CHARS: usize = 8800;
const MAX_SPILL_FILES: usize = 50;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn clamp_budget(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_MAX_CHARS)
        .clamp(MIN_MAX_CHARS, MAX_MAX_CHARS)
}

pub fn spill_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    match home {
        Some(base) => base.join(".gemini").join("cache").join("agy-intel").join("spills"),
        None => std::env::temp_dir().join("agy-intel-spills"),
    }
}

pub fn enforce_budget(text: String, requested_max: Option<usize>, tool_name: &str) -> String {
    let limit = clamp_budget(requested_max);
    if text.len() <= limit {
        return text;
    }

    let total_bytes = text.len();
    let trailer = match write_spill_file(&text, tool_name) {
        Ok(spill_path) => format!(
            "\n\n... [truncated; total {total_bytes} bytes, tool={tool_name}]\nFull output saved: {}",
            spill_path.display()
        ),
        Err(err) => format!(
            "\n\n... [truncated; total {total_bytes} bytes, tool={tool_name}; spill write failed: {err}]"
        ),
    };

    let head_budget = limit.saturating_sub(trailer.len());
    let cut = utf8_floor_boundary(&text, head_budget);
    let mut out = String::with_capacity(cut + trailer.len());
    out.push_str(&text[..cut]);
    out.push_str(&trailer);
    out
}

pub fn spill_stats() -> (usize, u64, PathBuf) {
    let dir = spill_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0, dir);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                count += 1;
                bytes += meta.len();
            }
        }
    }
    (count, bytes, dir)
}

fn utf8_floor_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn write_spill_file(content: &str, tool_name: &str) -> Result<PathBuf, String> {
    let dir = spill_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_tool: String = tool_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let filename = format!("spill-{safe_tool}-{epoch_ms}-{seq}.txt");
    let path = dir.join(filename);
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    prune_old_spills(&dir);
    Ok(path)
}

fn prune_old_spills(dir: &PathBuf) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            Some((mtime, e.path()))
        })
        .collect();

    if files.len() <= MAX_SPILL_FILES {
        return;
    }
    files.sort_by_key(|(mtime, _)| *mtime);
    let to_remove = files.len() - MAX_SPILL_FILES;
    for (_, p) in files.into_iter().take(to_remove) {
        let _ = std::fs::remove_file(p);
    }
}
