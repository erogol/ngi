//! Tests for atomic index publication and coherence checking.
//!
//! Before this work, `write_index_with_meta` truncated the live files in place
//! and `index --force` deleted `.ngi/` before rebuilding. Concurrent readers saw
//! `lookup.ngi truncated` / `No such file` errors or silently empty results.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ngi::indexer::{build_index, InMemoryIndex, IndexStats, DEFAULT_MAX_FILE_SIZE};
use ngi::storage::{write_index, IndexIncoherent, MappedIndex};

fn ngi_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ngi"))
}

fn small_index(seed: u32) -> InMemoryIndex {
    let mut postings: HashMap<u64, Vec<u32>> = HashMap::new();
    for i in 0..(50 + seed) {
        postings.insert(0x1000 + i as u64 * 7919, vec![i % 3, 3 + i % 5]);
    }
    let files: Vec<String> = (0..8).map(|i| format!("src/file_{}_{}.rs", seed, i)).collect();
    InMemoryIndex {
        files,
        postings,
        stats: IndexStats {
            file_count: 8,
            ngram_count: 50 + seed as usize,
            total_ngrams: 50 + seed as usize,
            build_duration: Duration::from_millis(1),
            skipped_binary: 0,
            skipped_large: 0,
            skipped_errors: 0,
        },
    }
}

fn is_incoherent(err: &anyhow::Error) -> bool {
    err.downcast_ref::<IndexIncoherent>().is_some()
}

fn tmp_files(index_dir: &Path) -> Vec<String> {
    fs::read_dir(index_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp."))
        .collect()
}

// ============================================================================
// Manifest written and verified
// ============================================================================

#[test]
fn written_index_opens_and_has_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().join(".ngi");
    write_index(&small_index(0), &index_dir, dir.path()).unwrap();

    let meta = fs::read_to_string(index_dir.join("meta.json")).unwrap();
    for key in ["\"gen\"", "\"postings_len\"", "\"postings_crc32\"", "\"lookup_len\"", "\"files_txt_len\"", "\"files_txt_crc32\""] {
        assert!(meta.contains(key), "meta.json missing {key}: {meta}");
    }

    let idx = MappedIndex::open(&index_dir).unwrap();
    assert_eq!(idx.file_count(), 8);
    assert!(tmp_files(&index_dir).is_empty(), "temp files left behind");
}

#[test]
fn same_length_files_txt_change_is_incoherent() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().join(".ngi");
    write_index(&small_index(0), &index_dir, dir.path()).unwrap();

    let path = index_dir.join("files.txt");
    let mut bytes = fs::read(&path).unwrap();
    // Flip one byte, keep the length identical (a renamed file in another build).
    bytes[4] = if bytes[4] == b'x' { b'y' } else { b'x' };
    fs::write(&path, &bytes).unwrap();

    let err = MappedIndex::open(&index_dir).err().expect("open should fail");
    assert!(is_incoherent(&err), "expected IndexIncoherent, got: {err:#}");
}

#[test]
fn truncated_postings_is_incoherent() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().join(".ngi");
    write_index(&small_index(0), &index_dir, dir.path()).unwrap();

    let path = index_dir.join("postings.ngi");
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();

    let err = MappedIndex::open(&index_dir).err().expect("open should fail");
    assert!(is_incoherent(&err), "expected IndexIncoherent, got: {err:#}");
}

#[test]
fn lookup_from_other_generation_is_incoherent() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let a = dir_a.path().join(".ngi");
    let b = dir_b.path().join(".ngi");
    write_index(&small_index(0), &a, dir_a.path()).unwrap();
    write_index(&small_index(1), &b, dir_b.path()).unwrap();

    fs::copy(b.join("lookup.ngi"), a.join("lookup.ngi")).unwrap();
    let err = MappedIndex::open(&a).err().expect("open should fail");
    assert!(is_incoherent(&err), "expected IndexIncoherent, got: {err:#}");
}

#[test]
fn manifest_without_gen_is_incoherent() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().join(".ngi");
    write_index(&small_index(0), &index_dir, dir.path()).unwrap();

    // Simulate an index written by a pre-manifest binary.
    fs::write(index_dir.join("meta.json"), "{\n  \"version\": 1,\n  \"file_count\": 8\n}\n").unwrap();
    let err = MappedIndex::open(&index_dir).err().expect("open should fail");
    assert!(is_incoherent(&err), "expected IndexIncoherent, got: {err:#}");
}

// ============================================================================
// Readers never observe a partial publish
// ============================================================================

#[test]
fn concurrent_reader_never_sees_partial_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let index_dir = root.join(".ngi");
    write_index(&small_index(0), &index_dir, &root).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let stop = stop.clone();
        let index_dir = index_dir.clone();
        let root = root.clone();
        thread::spawn(move || {
            let mut seed = 1u32;
            while !stop.load(Ordering::Relaxed) {
                write_index(&small_index(seed % 40), &index_dir, &root).unwrap();
                seed += 1;
            }
        })
    };

    for i in 0..200 {
        match MappedIndex::open(&index_dir) {
            Ok(idx) => assert_eq!(idx.file_count(), 8, "open #{i} returned wrong file count"),
            Err(e) => panic!("open #{i} failed during concurrent publish: {e:#}"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(tmp_files(&index_dir).is_empty(), "temp files left behind");
}

// ============================================================================
// Binary behaviour
// ============================================================================

fn make_tree(root: &Path, n: usize) {
    fs::create_dir_all(root.join("src")).unwrap();
    for i in 0..n {
        let body: String = (0..40)
            .map(|k| format!("fn item_{i}_{k}() {{ let needle_{i} = {k}; }}\n"))
            .collect();
        fs::write(root.join(format!("src/f{i}.rs")), body).unwrap();
    }
}

#[test]
fn force_index_keeps_lookup_present_at_all_times() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    make_tree(&root, 300);
    assert!(ngi_bin().args(["index"]).current_dir(&root).status().unwrap().success());
    let lookup = root.join(".ngi/lookup.ngi");
    assert!(lookup.exists());

    let stop = Arc::new(AtomicBool::new(false));
    let poller = {
        let stop = stop.clone();
        let lookup = lookup.clone();
        thread::spawn(move || {
            let mut missing = 0usize;
            let mut polls = 0usize;
            while !stop.load(Ordering::Relaxed) {
                polls += 1;
                if !lookup.exists() {
                    missing += 1;
                }
                thread::sleep(Duration::from_micros(200));
            }
            (polls, missing)
        })
    };

    for _ in 0..3 {
        let st = ngi_bin().args(["index", "--force"]).current_dir(&root).status().unwrap();
        assert!(st.success());
    }
    stop.store(true, Ordering::Relaxed);
    let (polls, missing) = poller.join().unwrap();
    assert!(polls > 10, "poller barely ran ({polls} polls)");
    assert_eq!(missing, 0, "lookup.ngi was missing in {missing}/{polls} polls");
}

#[test]
fn two_concurrent_force_indexes_leave_coherent_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    make_tree(&root, 300);

    let mut children: Vec<_> = (0..2)
        .map(|_| ngi_bin().args(["index", "--force"]).current_dir(&root).spawn().unwrap())
        .collect();
    for c in children.iter_mut() {
        assert!(c.wait().unwrap().success());
    }

    let idx = MappedIndex::open(&root.join(".ngi")).unwrap();
    assert_eq!(idx.file_count(), 300);
    assert!(tmp_files(&root.join(".ngi")).is_empty());
}

#[test]
fn search_self_heals_torn_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    make_tree(&root, 20);
    assert!(ngi_bin().args(["index"]).current_dir(&root).status().unwrap().success());

    // Tear the index: replace postings.ngi with one from an unrelated build.
    let other = tempfile::tempdir().unwrap();
    make_tree(other.path(), 5);
    let other_index = build_index(other.path(), DEFAULT_MAX_FILE_SIZE).unwrap();
    write_index(&other_index, &other.path().join(".ngi"), other.path()).unwrap();
    fs::copy(other.path().join(".ngi/postings.ngi"), root.join(".ngi/postings.ngi")).unwrap();
    assert!(MappedIndex::open(&root.join(".ngi")).is_err());

    let out = ngi_bin()
        .args(["search", "--json", "--no-color", "needle_7 "])
        .current_dir(&root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "search failed: {stderr}");
    assert!(stdout.contains("src/f7.rs"), "expected a match in f7.rs, got: {stdout}\n{stderr}");
    assert!(MappedIndex::open(&root.join(".ngi")).is_ok(), "index not healed");
}

#[test]
fn zero_byte_lookup_is_incoherent_not_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().join(".ngi");
    write_index(&small_index(0), &index_dir, dir.path()).unwrap();

    fs::write(index_dir.join("lookup.ngi"), b"").unwrap();
    let err = MappedIndex::open(&index_dir).err().expect("open should fail");
    assert!(is_incoherent(&err), "expected IndexIncoherent, got: {err:#}");
}

#[test]
fn open_succeeds_when_publish_lock_is_mode_0444() {
    let dir = tempfile::tempdir().unwrap();
    let index_dir = dir.path().join(".ngi");
    write_index(&small_index(0), &index_dir, dir.path()).unwrap();

    // Simulate an index built by another user: lock file not writable.
    let lock = index_dir.join("publish.lock");
    let mut perms = fs::metadata(&lock).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o444);
    fs::set_permissions(&lock, perms).unwrap();

    assert!(MappedIndex::open(&index_dir).is_ok());
}

// ============================================================================
// Search auto-reindex falls back to a full rebuild
// ============================================================================

fn append_late_needle(root: &Path) {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .append(true)
        .open(root.join("src/f3.rs"))
        .unwrap();
    f.write_all(b"fn late_needle_fn() {}\n").unwrap();
}

fn search_late_needle(root: &Path) -> (bool, String, String) {
    let out = ngi_bin()
        .args(["search", "--json", "--no-color", "late_needle_fn"])
        .current_dir(root)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn search_rebuilds_when_filemeta_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    make_tree(&root, 20);
    assert!(ngi_bin().args(["index"]).current_dir(&root).status().unwrap().success());

    fs::write(root.join(".ngi/filemeta.bin"), b"garbage").unwrap();
    append_late_needle(&root);

    let (ok, stdout, stderr) = search_late_needle(&root);
    assert!(ok, "search failed: {stderr}");
    assert!(stdout.contains("src/f3.rs"), "stale index served: {stdout}\n{stderr}");
    assert!(stderr.contains("rebuilding in full"), "no fallback message: {stderr}");
    assert!(!stderr.contains("freshness check still fails"), "{stderr}");
    let report = ngi::freshness::check_freshness(&root.join(".ngi"), &root).unwrap();
    assert!(report.is_fresh, "index not fresh after rebuild");
}

#[test]
fn search_rebuilds_when_filemeta_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    make_tree(&root, 20);
    assert!(ngi_bin().args(["index"]).current_dir(&root).status().unwrap().success());

    fs::remove_file(root.join(".ngi/filemeta.bin")).unwrap();
    append_late_needle(&root);

    let (ok, stdout, stderr) = search_late_needle(&root);
    assert!(ok, "search failed: {stderr}");
    assert!(stdout.contains("src/f3.rs"), "stale index served: {stdout}\n{stderr}");
    assert!(root.join(".ngi/filemeta.bin").exists(), "filemeta.bin not restored");
}

#[test]
fn search_keeps_old_index_when_incremental_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    make_tree(&root, 300);
    assert!(ngi_bin().args(["index"]).current_dir(&root).status().unwrap().success());
    let lookup = root.join(".ngi/lookup.ngi");

    fs::write(root.join(".ngi/filemeta.bin"), b"garbage").unwrap();
    append_late_needle(&root);

    let stop = Arc::new(AtomicBool::new(false));
    let poller = {
        let stop = stop.clone();
        let lookup = lookup.clone();
        thread::spawn(move || {
            let mut missing = 0usize;
            while !stop.load(Ordering::Relaxed) {
                if !lookup.exists() {
                    missing += 1;
                }
                thread::sleep(Duration::from_micros(200));
            }
            missing
        })
    };

    let (ok, stdout, stderr) = search_late_needle(&root);
    stop.store(true, Ordering::Relaxed);
    let missing = poller.join().unwrap();

    assert!(ok, "search failed: {stderr}");
    assert!(stdout.contains("src/f3.rs"), "stale index served: {stdout}\n{stderr}");
    assert_eq!(missing, 0, "lookup.ngi was missing during the fallback rebuild");
    assert!(MappedIndex::open(&root.join(".ngi")).is_ok());
}
