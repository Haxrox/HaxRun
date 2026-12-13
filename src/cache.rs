use crate::types::{IterationMetadata, TargetMetadata};
use crate::util::{now_ms, resolve_path, write_json_atomic};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedFileStat {
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub size: u64,
    pub ino: u64,
    pub dev: u64,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishedTargetRecord {
    pub target_name: String,
    pub generation_id: String,
    pub config_digest: String,
    pub input_digest: String,
    pub dep_generations: BTreeMap<String, String>,
    pub outputs: Vec<String>,
    pub uses_default_marker: bool,
    pub metadata: TargetMetadata,
    pub stat_cache: BTreeMap<String, CachedFileStat>,
    pub published_at_ms: u64,
}

pub struct RunGuard {
    _lock_file: File,
    pub run_dir: PathBuf,
    pub generation_id: String,
}

pub fn ini_namespace_hash(canonical_ini: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ini_v1:");
    hasher.update(canonical_ini.to_string_lossy().as_bytes());
    hasher.finalize().to_hex()[..16].to_string()
}

pub fn target_namespace_hash(canonical_ini: &Path, target_name: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"target_v1:");
    hasher.update(canonical_ini.to_string_lossy().as_bytes());
    hasher.update(&[0]);
    hasher.update(target_name.as_bytes());
    hasher.finalize().to_hex()[..24].to_string()
}

pub fn flow_state_dir(state_root: &Path, canonical_ini: &Path) -> PathBuf {
    state_root
        .join("flows")
        .join(ini_namespace_hash(canonical_ini))
}

pub fn target_state_dir(state_root: &Path, canonical_ini: &Path, target_name: &str) -> PathBuf {
    flow_state_dir(state_root, canonical_ini)
        .join("targets")
        .join(target_namespace_hash(canonical_ini, target_name))
}

#[allow(clippy::too_many_arguments)] // The digest includes each independent cache input.
pub fn compute_config_digest(
    cmd: &str,
    rundir: &Path,
    outputs: &[String],
    repeat: usize,
    fail_fast: bool,
    if_expr: &str,
    vars: &BTreeMap<String, String>,
    shell: &str,
) -> String {
    let mut h = blake3::Hasher::new();
    let feed = |h: &mut blake3::Hasher, tag: &str, val: &str| {
        h.update(tag.as_bytes());
        h.update(&(val.len() as u64).to_le_bytes());
        h.update(val.as_bytes());
    };
    feed(&mut h, "cmd", cmd);
    feed(&mut h, "rundir", &rundir.to_string_lossy());
    feed(&mut h, "repeat", &repeat.to_string());
    feed(&mut h, "fail_fast", if fail_fast { "1" } else { "0" });
    feed(&mut h, "if", if_expr);
    feed(&mut h, "shell", shell);
    for o in outputs {
        feed(&mut h, "out", o);
    }
    for (k, v) in vars {
        feed(&mut h, "vk", k);
        feed(&mut h, "vv", v);
    }
    h.finalize().to_hex().to_string()
}

pub fn compute_input_digest(
    rundir: &Path,
    effective_inputs: &[String],
    prev_stat_cache: Option<&BTreeMap<String, CachedFileStat>>,
) -> (String, BTreeMap<String, CachedFileStat>) {
    let mut h = blake3::Hasher::new();
    let mut new_stat_cache = BTreeMap::new();
    let mut hardlinks: HashMap<(u64, u64), usize> = HashMap::new();

    if effective_inputs.is_empty() {
        h.update(b"EMPTY_INPUTS_V1");
        return (h.finalize().to_hex().to_string(), new_stat_cache);
    }

    let mut sorted_inputs: Vec<String> = effective_inputs.to_vec();
    sorted_inputs.sort();
    sorted_inputs.dedup();

    for inp in sorted_inputs {
        let abs = resolve_path(rundir, Path::new(&inp));
        h.update(b"INP:");
        h.update(&(inp.len() as u64).to_le_bytes());
        h.update(inp.as_bytes());
        hash_path_entry(
            &abs,
            &inp,
            &mut h,
            &mut hardlinks,
            prev_stat_cache,
            &mut new_stat_cache,
        );
    }

    (h.finalize().to_hex().to_string(), new_stat_cache)
}

fn hash_path_entry(
    abs: &Path,
    rel_key: &str,
    h: &mut blake3::Hasher,
    hardlinks: &mut HashMap<(u64, u64), usize>,
    prev_stat_cache: Option<&BTreeMap<String, CachedFileStat>>,
    new_stat_cache: &mut BTreeMap<String, CachedFileStat>,
) {
    let Ok(meta) = fs::symlink_metadata(abs) else {
        h.update(b"MISSING\0");
        return;
    };

    let ft = meta.file_type();
    let mode = meta.mode() & 0o7777;
    h.update(&mode.to_le_bytes());

    let dev = meta.dev();
    let ino = meta.ino();
    let nlink = meta.nlink();
    if nlink > 1 && !ft.is_dir() {
        let next_id = hardlinks.len();
        let hl_id = *hardlinks.entry((dev, ino)).or_insert(next_id);
        h.update(b"HL");
        h.update(&(hl_id as u64).to_le_bytes());
    }

    if ft.is_symlink() {
        h.update(b"SYMLINK");
        match fs::read_link(abs) {
            Ok(target) => {
                let ts = target.to_string_lossy();
                h.update(&(ts.len() as u64).to_le_bytes());
                h.update(ts.as_bytes());
            }
            Err(_) => {
                h.update(b"UNREADABLE");
            }
        }
    } else if ft.is_dir() {
        h.update(b"DIR");
        match fs::read_dir(abs) {
            Ok(rd) => {
                let mut names: Vec<String> = rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                h.update(&(names.len() as u64).to_le_bytes());
                for name in names {
                    h.update(&(name.len() as u64).to_le_bytes());
                    h.update(name.as_bytes());
                    let child_abs = abs.join(&name);
                    let child_key = format!("{}/{}", rel_key, name);
                    hash_path_entry(
                        &child_abs,
                        &child_key,
                        h,
                        hardlinks,
                        prev_stat_cache,
                        new_stat_cache,
                    );
                }
            }
            Err(_) => {
                h.update(b"UNREADABLE_DIR");
            }
        }
    } else if ft.is_file() {
        h.update(b"FILE");
        let size = meta.size();
        let mtime_sec = meta.mtime();
        let mtime_nsec = meta.mtime_nsec();

        let content_hash = if let Some(prev) = prev_stat_cache.and_then(|c| c.get(rel_key)) {
            if prev.mtime_sec == mtime_sec
                && prev.mtime_nsec == mtime_nsec
                && prev.size == size
                && prev.ino == ino
                && prev.dev == dev
            {
                prev.content_hash.clone()
            } else {
                hash_file_contents(abs)
            }
        } else {
            hash_file_contents(abs)
        };

        h.update(&size.to_le_bytes());
        h.update(content_hash.as_bytes());
        new_stat_cache.insert(
            rel_key.to_string(),
            CachedFileStat {
                mtime_sec,
                mtime_nsec,
                size,
                ino,
                dev,
                content_hash,
            },
        );
    } else {
        h.update(b"OTHER");
    }
}

fn hash_file_contents(path: &Path) -> String {
    let Ok(mut f) = File::open(path) else {
        return "UNREADABLE".to_string();
    };
    let mut h = blake3::Hasher::new();
    let mut buf = [0u8; 65536];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                h.update(&buf[..n]);
            }
            Err(_) => return "READ_ERROR".to_string(),
        }
    }
    h.finalize().to_hex().to_string()
}

pub fn load_latest_record(
    state_root: &Path,
    canonical_ini: &Path,
    target_name: &str,
) -> Option<PublishedTargetRecord> {
    let path = target_state_dir(state_root, canonical_ini, target_name).join("latest.json");
    let bytes = fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[allow(clippy::too_many_arguments)] // Keep the cache validation inputs explicit at call sites.
pub fn validate_cache_hit(
    state_root: &Path,
    canonical_ini: &Path,
    target_name: &str,
    rundir: &Path,
    config_digest: &str,
    effective_inputs: &[String],
    declared_outputs: &[String],
    dep_generations: &BTreeMap<String, String>,
) -> Option<PublishedTargetRecord> {
    let record = load_latest_record(state_root, canonical_ini, target_name)?;
    if !record.metadata.success {
        return None;
    }
    if record.config_digest != config_digest {
        return None;
    }
    if &record.dep_generations != dep_generations {
        return None;
    }

    // Check outputs exist
    if declared_outputs.is_empty() {
        let marker = target_state_dir(state_root, canonical_ini, target_name)
            .join("runs")
            .join(&record.generation_id)
            .join("completed");
        if !marker.exists() {
            return None;
        }
    } else {
        for out in declared_outputs {
            let p = resolve_path(rundir, Path::new(out));
            if fs::symlink_metadata(&p).is_err() {
                return None;
            }
        }
    }

    let (input_digest, _) =
        compute_input_digest(rundir, effective_inputs, Some(&record.stat_cache));
    if input_digest != record.input_digest {
        return None;
    }

    Some(record)
}

pub fn begin_target_run(
    state_root: &Path,
    canonical_ini: &Path,
    target_name: &str,
) -> io::Result<RunGuard> {
    let tdir = target_state_dir(state_root, canonical_ini, target_name);
    let runs_dir = tdir.join("runs");
    fs::create_dir_all(&runs_dir)?;

    let pid = std::process::id();
    let ts = now_ms();
    let mut attempt = 0usize;
    let (generation_id, run_dir) = loop {
        let gen_id = if attempt == 0 {
            format!("{}-{}", ts, pid)
        } else {
            format!("{}-{}-{}", ts, pid, attempt)
        };
        let dir = runs_dir.join(&gen_id);
        match fs::create_dir(&dir) {
            Ok(()) => break (gen_id, dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                attempt += 1;
                continue;
            }
            Err(e) => return Err(e),
        }
    };

    let lock_path = run_dir.join("lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;

    let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(RunGuard {
        _lock_file: lock_file,
        run_dir,
        generation_id,
    })
}

pub fn write_iteration_state(
    run_dir: &Path,
    iteration: usize,
    log_bytes: &[u8],
    meta: &IterationMetadata,
) -> io::Result<()> {
    let log_path = run_dir.join(format!("iteration-{}.log", iteration));
    fs::write(&log_path, log_bytes)?;
    let json_path = run_dir.join(format!("iteration-{}.json", iteration));
    write_json_atomic(&json_path, meta)
}

pub fn publish_target_record(
    state_root: &Path,
    canonical_ini: &Path,
    guard: &RunGuard,
    record: &PublishedTargetRecord,
) -> io::Result<()> {
    if record.metadata.success {
        let marker = guard.run_dir.join("completed");
        fs::write(&marker, format!("{}\n", record.generation_id))?;
    }
    let tdir = target_state_dir(state_root, canonical_ini, &record.target_name);
    let latest_path = tdir.join("latest.json");
    write_json_atomic(&latest_path, record)?;

    // Asynchronous GC of unreferenced dead run directories
    let runs_dir = tdir.join("runs");
    let keep_gen = record.generation_id.clone();
    std::thread::spawn(move || {
        gc_dead_runs(&runs_dir, Some(&keep_gen));
    });
    Ok(())
}

pub fn try_acquire_dead_lock(run_dir: &Path) -> bool {
    let lock_path = run_dir.join("lock");
    let Ok(f) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        // No lock file: treat as dead if older or missing
        return true;
    };
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    rc == 0
}

pub fn gc_dead_runs(runs_dir: &Path, keep_gen: Option<&str>) {
    let Ok(entries) = fs::read_dir(runs_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(keep) = keep_gen
            && name == keep
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() && try_acquire_dead_lock(&path) {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

pub fn clean_target_state_and_outputs(
    state_root: &Path,
    canonical_ini: &Path,
    target_name: &str,
    rundir: &Path,
    declared_outputs: &[String],
    declared_inputs: &[String],
) -> io::Result<()> {
    // 1. Remove declared outputs (never recursively delete output directories; preserve anything in INPUTS)
    let input_set: std::collections::HashSet<PathBuf> = declared_inputs
        .iter()
        .map(|i| resolve_path(rundir, Path::new(i)))
        .collect();

    for out in declared_outputs {
        let p = resolve_path(rundir, Path::new(out));
        if input_set.contains(&p) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_dir() {
                // Never recursively delete output directories; only remove if empty? Spec:
                // "never recursively deleting output directories; list an output directory in INPUTS to preserve it"
                // Leaving directories intact (or remove_dir only if empty, not recursive) is safe;
                // let's leave non-empty directories untouched and only remove files/symlinks.
                let _ = fs::remove_dir(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }

    // 2. Remove saved results, completion marker, and dead runs
    let tdir = target_state_dir(state_root, canonical_ini, target_name);
    let latest_path = tdir.join("latest.json");
    if latest_path.exists() {
        let _ = fs::remove_file(&latest_path);
    }
    let runs_dir = tdir.join("runs");
    if runs_dir.exists() {
        gc_dead_runs(&runs_dir, None);
    }
    Ok(())
}

pub fn clean_all_flow_metadata(state_root: &Path, canonical_ini: &Path) -> io::Result<()> {
    let fdir = flow_state_dir(state_root, canonical_ini);
    let targets_dir = fdir.join("targets");
    if !targets_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(&targets_dir)?.flatten() {
        let tdir = entry.path();
        if !tdir.is_dir() {
            continue;
        }
        let latest = tdir.join("latest.json");
        if latest.exists() {
            let _ = fs::remove_file(&latest);
        }
        let runs_dir = tdir.join("runs");
        if runs_dir.exists() {
            gc_dead_runs(&runs_dir, None);
        }
        // Remove target dir if empty (no active runs)
        let _ = fs::remove_dir(&runs_dir);
        let _ = fs::remove_dir(&tdir);
    }
    Ok(())
}
