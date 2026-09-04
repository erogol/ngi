//! On-disk storage format and mmap reader for the n-gram index.
//!
//! Files in the `.ngi/` directory:
//! - `lookup.ngi`:   32-byte header + sorted array of 16-byte entries (hash, offset, length)
//! - `postings.ngi`: contiguous blocks of delta+varint encoded file IDs
//! - `files.txt`:    one file path per line (file_id → path mapping)
//! - `meta.json`:    build metadata + coherence manifest (gen nonce, lengths, crc32)
//! - `build.lock`:   flock held by a writer for the whole rebuild
//! - `publish.lock`: flock held exclusive during the renames, shared during open

use std::cmp::Ordering;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use memmap2::Mmap;

// ---------------------------------------------------------------------------
// Atomic publication
// ---------------------------------------------------------------------------
//
// Index files are never written in place. Each file is streamed into a temp
// file in the same directory, fsynced, then renamed over the live name. The
// renames happen under an exclusive `publish.lock`; readers hold the same lock
// shared while they open, so a reader never sees a mix of two generations.
// Writers hold `build.lock` exclusive for the whole rebuild so concurrent
// stale searches produce one rebuild, not N.

const BUILD_LOCK: &str = "build.lock";
const PUBLISH_LOCK: &str = "publish.lock";
const TMP_MARKER: &str = ".tmp.";

/// Error returned by `MappedIndex::open` when the files on disk do not belong
/// to one coherent generation (torn publish, pre-manifest binary, corruption).
/// Callers treat this as "stale — rebuild".
#[derive(Debug)]
pub struct IndexIncoherent(pub String);

impl std::fmt::Display for IndexIncoherent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "index incoherent: {}", self.0)
    }
}

impl std::error::Error for IndexIncoherent {}

/// Guard that holds a file lock until dropped.
pub struct LockGuard {
    _file: fs::File,
}

fn lock_file(index_dir: &Path, name: &str) -> Result<fs::File> {
    if !index_dir.is_dir() {
        return Err(IndexIncoherent(format!(
            "index directory {} does not exist",
            index_dir.display()
        ))
        .into());
    }
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(index_dir.join(name))
        .with_context(|| format!("failed to open {name}"))
}

/// Take the exclusive build lock. Blocks while another process rebuilds.
pub fn build_lock(index_dir: &Path) -> Result<LockGuard> {
    fs::create_dir_all(index_dir)
        .with_context(|| format!("failed to create {}", index_dir.display()))?;
    let file = lock_file(index_dir, BUILD_LOCK)?;
    file.lock().context("failed to lock build.lock")?;
    Ok(LockGuard { _file: file })
}

fn publish_lock_exclusive(index_dir: &Path) -> Result<LockGuard> {
    let file = lock_file(index_dir, PUBLISH_LOCK)?;
    file.lock().context("failed to lock publish.lock")?;
    Ok(LockGuard { _file: file })
}

fn publish_lock_shared(index_dir: &Path) -> Result<LockGuard> {
    // Readers open the lock file read-only so a read-only checkout still
    // works; flock does not need write access. Fall back to creating it only
    // when it is missing (index published before lock files existed).
    let file = match fs::File::open(index_dir.join(PUBLISH_LOCK)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => lock_file(index_dir, PUBLISH_LOCK)?,
        Err(e) => {
            return Err(IndexIncoherent(format!("failed to open publish.lock: {e}")).into());
        }
    };
    file.lock_shared().context("failed to lock publish.lock (shared)")?;
    Ok(LockGuard { _file: file })
}

/// Remove temp files left by a crashed writer. Call only under the build lock.
pub fn sweep_temp_files(index_dir: &Path) {
    let Ok(entries) = fs::read_dir(index_dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().contains(TMP_MARKER) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn random_u64() -> u64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64,
    );
    h.write_u32(std::process::id());
    h.finish()
}

/// A file being written for later atomic publication.
struct StagedFile {
    tmp_path: PathBuf,
    final_path: PathBuf,
    writer: BufWriter<fs::File>,
    len: u64,
    crc: crc32fast::Hasher,
    finished: bool,
}

/// A fully written, fsynced temp file waiting for its rename.
struct Staged {
    tmp_path: PathBuf,
    final_path: PathBuf,
    len: u64,
    crc32: u32,
}

impl StagedFile {
    fn create(index_dir: &Path, name: &str) -> Result<Self> {
        let tmp_path = index_dir.join(format!(
            "{name}{TMP_MARKER}{}.{}",
            std::process::id(),
            random_u64()
        ));
        let file = fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        Ok(StagedFile {
            tmp_path,
            final_path: index_dir.join(name),
            writer: BufWriter::new(file),
            len: 0,
            crc: crc32fast::Hasher::new(),
            finished: false,
        })
    }

    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.writer.write_all(data)?;
        self.len += data.len() as u64;
        self.crc.update(data);
        Ok(())
    }

    /// Flush and fsync. The temp file survives the drop of `self` after this.
    fn finish(mut self) -> Result<Staged> {
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        self.finished = true;
        Ok(Staged {
            tmp_path: self.tmp_path.clone(),
            final_path: self.final_path.clone(),
            len: self.len,
            crc32: self.crc.clone().finalize(),
        })
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

/// Rename every staged file over its live name, in order, under the exclusive
/// publish lock. Removes the temp files on failure.
fn publish(index_dir: &Path, staged: Vec<Staged>) -> Result<()> {
    let _guard = publish_lock_exclusive(index_dir)?;
    let mut pending = staged.into_iter();
    for s in pending.by_ref() {
        if let Err(e) = fs::rename(&s.tmp_path, &s.final_path) {
            let _ = fs::remove_file(&s.tmp_path);
            for rest in pending {
                let _ = fs::remove_file(&rest.tmp_path);
            }
            return Err(e).with_context(|| format!("failed to publish {}", s.final_path.display()));
        }
    }
    Ok(())
}

/// Coherence manifest stored in meta.json.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub generation: u64,
    pub postings_len: u64,
    pub postings_crc32: u32,
    pub lookup_len: u64,
    pub files_txt_len: u64,
    pub files_txt_crc32: u32,
}

/// Extract an unsigned integer value for `key` from a flat JSON object.
/// meta.json is written by this crate with integer values only, so a
/// dependency-free scan is enough.
pub fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{}\":", key);
    let pos = json.find(&pattern)?;
    let rest = &json[pos + pattern.len()..];
    let trimmed = rest.trim_start();
    let end = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    trimmed[..end].parse().ok()
}

fn read_manifest(index_dir: &Path) -> Result<Manifest> {
    let text = fs::read_to_string(index_dir.join("meta.json"))
        .map_err(|e| IndexIncoherent(format!("failed to read meta.json: {e}")))?;
    let field = |key: &str| extract_json_u64(&text, key);
    let u32_field = |key: &str| field(key).and_then(|v| u32::try_from(v).ok());
    match (
        field("gen"),
        field("postings_len"),
        u32_field("postings_crc32"),
        field("lookup_len"),
        field("files_txt_len"),
        u32_field("files_txt_crc32"),
    ) {
        (Some(g), Some(pl), Some(pc), Some(ll), Some(fl), Some(fc)) => Ok(Manifest {
            generation: g,
            postings_len: pl,
            postings_crc32: pc,
            lookup_len: ll,
            files_txt_len: fl,
            files_txt_crc32: fc,
        }),
        _ => Err(IndexIncoherent(
            "meta.json has no coherence manifest (index written by an older ngi)".into(),
        )
        .into()),
    }
}

// ---------------------------------------------------------------------------
// File metadata for incremental reindex
// ---------------------------------------------------------------------------

/// Per-file metadata stored at index time for freshness checking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub path: String,
    pub mtime: u64,
    pub size: u64,
}

/// Write file metadata to `filemeta.bin` in the index directory.
///
/// Format: num_files(u64) then for each file: path_len(u32), path bytes, mtime(u64), size(u64).
pub fn write_filemeta(states: &[FileState], index_dir: &Path) -> Result<()> {
    fs::create_dir_all(index_dir)?;
    let staged = stage_filemeta(states, index_dir)?;
    publish(index_dir, vec![staged])
}

fn stage_filemeta(states: &[FileState], index_dir: &Path) -> Result<Staged> {
    let mut staged = StagedFile::create(index_dir, "filemeta.bin")?;
    staged
        .write_all(&encode_filemeta(states))
        .context("failed to write filemeta.bin")?;
    staged.finish()
}

fn encode_filemeta(states: &[FileState]) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();
    buf.extend_from_slice(&(states.len() as u64).to_le_bytes());
    for s in states {
        let path_bytes = s.path.as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(path_bytes);
        buf.extend_from_slice(&s.mtime.to_le_bytes());
        buf.extend_from_slice(&s.size.to_le_bytes());
    }
    buf
}

/// Read file metadata from `filemeta.bin`.
pub fn read_filemeta(index_dir: &Path) -> Result<Vec<FileState>> {
    let path = index_dir.join("filemeta.bin");
    let data = fs::read(&path).context("failed to read filemeta.bin")?;
    if data.len() < 8 {
        bail!("filemeta.bin too small");
    }
    let num_files = u64::from_le_bytes(data[0..8].try_into()?) as usize;
    let mut states = Vec::with_capacity(num_files);
    let mut pos = 8;
    for _ in 0..num_files {
        if pos + 4 > data.len() {
            bail!("filemeta.bin truncated (path_len)");
        }
        let path_len = u32::from_le_bytes(data[pos..pos + 4].try_into()?) as usize;
        pos += 4;
        if pos + path_len > data.len() {
            bail!("filemeta.bin truncated (path)");
        }
        let file_path = std::str::from_utf8(&data[pos..pos + path_len])
            .context("invalid UTF-8 in filemeta path")?
            .to_string();
        pos += path_len;
        if pos + 16 > data.len() {
            bail!("filemeta.bin truncated (mtime/size)");
        }
        let mtime = u64::from_le_bytes(data[pos..pos + 8].try_into()?);
        pos += 8;
        let size = u64::from_le_bytes(data[pos..pos + 8].try_into()?);
        pos += 8;
        states.push(FileState {
            path: file_path,
            mtime,
            size,
        });
    }
    Ok(states)
}

use crate::indexer::InMemoryIndex;

const MAGIC: [u8; 4] = *b"NGI\x01";
/// v4 = v3 layout with the generation nonce in the reserved header bytes (24..32)
/// and a coherence manifest in meta.json.
const VERSION: u32 = 4;
/// We accept older versions for backward compatibility of the byte layout;
/// they still fail the manifest check and get rebuilt.
const VERSION_V1: u32 = 1;
const VERSION_V2: u32 = 2;
const VERSION_V3: u32 = 3;
const HEADER_SIZE: usize = 32;
const ENTRY_SIZE: usize = 16;

// ---------------------------------------------------------------------------
// Varint (LEB128) encoding / decoding
// ---------------------------------------------------------------------------

fn encode_varint(value: u32, buf: &mut Vec<u8>) {
    let mut v = value;
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn decode_varint(data: &[u8]) -> Result<(u32, usize)> {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    for (i, &byte) in data.iter().enumerate() {
        if shift >= 35 {
            bail!("varint overflow");
        }
        result |= ((byte & 0x7F) as u32) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Ok((result, i + 1));
        }
    }
    bail!("unexpected end of varint data")
}

// ---------------------------------------------------------------------------
// Delta + varint posting list codec (v3: just file IDs, no bloom masks)
// ---------------------------------------------------------------------------

fn encode_posting_list(file_ids: &[u32]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut prev: u32 = 0;
    for &fid in file_ids {
        encode_varint(fid - prev, &mut buf);
        prev = fid;
    }
    buf
}

/// Decode a v3/v1 posting list (no bloom masks) — just delta-varint file IDs.
fn decode_posting_list(data: &[u8]) -> Result<Vec<u32>> {
    let mut file_ids = Vec::new();
    let mut pos = 0;
    let mut prev: u32 = 0;
    while pos < data.len() {
        let (delta, consumed) = decode_varint(&data[pos..])?;
        prev = prev.checked_add(delta).context("file ID overflow")?;
        file_ids.push(prev);
        pos += consumed;
    }
    Ok(file_ids)
}

/// Decode a v2 posting list (with bloom masks) — ignores masks, returns just file IDs.
fn decode_posting_list_v2(data: &[u8]) -> Result<Vec<u32>> {
    let mut file_ids = Vec::new();
    let mut pos = 0;
    let mut prev: u32 = 0;
    while pos < data.len() {
        let (delta, consumed) = decode_varint(&data[pos..])?;
        pos += consumed;
        if pos + 2 > data.len() {
            bail!("v2 posting list truncated: missing bloom masks");
        }
        // Skip loc_mask and next_mask
        pos += 2;
        prev = prev.checked_add(delta).context("file ID overflow")?;
        file_ids.push(prev);
    }
    Ok(file_ids)
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Write an InMemoryIndex to disk at `index_dir` (the `.ngi/` directory).
///
/// `file_states` contains per-file mtime/size for freshness checking.
/// If `None`, filemeta.bin is not written (backwards-compatible).
pub fn write_index(
    index: &InMemoryIndex,
    index_dir: &Path,
    root: &Path,
) -> Result<()> {
    write_index_with_meta(index, index_dir, root, None, None)
}

/// Write an InMemoryIndex to disk, including optional file metadata and git HEAD.
pub fn write_index_with_meta(
    index: &InMemoryIndex,
    index_dir: &Path,
    root: &Path,
    file_states: Option<&[FileState]>,
    git_head: Option<&str>,
) -> Result<()> {
    fs::create_dir_all(index_dir)?;
    let generation = random_u64();

    // Sort n-grams by hash for binary-searchable lookup
    let mut sorted_hashes: Vec<u64> = index.postings.keys().copied().collect();
    sorted_hashes.sort_unstable();

    // 1. Stage postings.ngi — collect (hash, offset, length) for each entry
    let mut postings = StagedFile::create(index_dir, "postings.ngi")?;
    let mut entries: Vec<(u64, u32, u32)> = Vec::with_capacity(sorted_hashes.len());
    let mut offset: u32 = 0;

    for &hash in &sorted_hashes {
        let posting_list = &index.postings[&hash];
        let encoded = encode_posting_list(posting_list);
        let length = encoded.len() as u32;
        postings.write_all(&encoded)?;
        entries.push((hash, offset, length));
        offset += length;
    }
    let postings = postings.finish()?;

    // 2. Stage lookup.ngi — header + sorted entries
    let mut lookup = StagedFile::create(index_dir, "lookup.ngi")?;

    // Header (32 bytes)
    lookup.write_all(&MAGIC)?;
    lookup.write_all(&VERSION.to_le_bytes())?;
    lookup.write_all(&(entries.len() as u64).to_le_bytes())?;
    lookup.write_all(&(index.files.len() as u64).to_le_bytes())?;
    lookup.write_all(&generation.to_le_bytes())?; // v4: generation nonce

    // Entries (16 bytes each)
    for &(hash, off, len) in &entries {
        lookup.write_all(&hash.to_le_bytes())?;
        lookup.write_all(&off.to_le_bytes())?;
        lookup.write_all(&len.to_le_bytes())?;
    }
    let lookup = lookup.finish()?;

    // 3. Stage files.txt — one path per line
    let mut files_txt = StagedFile::create(index_dir, "files.txt")?;
    files_txt.write_all(index.files.join("\n").as_bytes())?;
    let files_txt = files_txt.finish()?;

    // 4. Stage filemeta.bin if provided
    let filemeta = match file_states {
        Some(states) => Some(stage_filemeta(states, index_dir)?),
        None => None,
    };

    // 5. Stage meta.json — build info plus the coherence manifest. Published
    //    last: it is the commit record readers validate every other file against.
    let root_escaped = root
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let built_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let duration_ms = index.stats.build_duration.as_millis();
    let git_head_line = match git_head {
        Some(h) => format!("  \"git_head\": \"{}\",\n", h),
        None => String::new(),
    };
    let meta = format!(
        "{{\n  \"version\": 1,\n  \"root\": \"{}\",\n{}  \"file_count\": {},\n  \"ngram_count\": {},\n  \"built_at_unix\": {},\n  \"build_duration_ms\": {},\n  \"gen\": {},\n  \"postings_len\": {},\n  \"postings_crc32\": {},\n  \"lookup_len\": {},\n  \"files_txt_len\": {},\n  \"files_txt_crc32\": {}\n}}\n",
        root_escaped,
        git_head_line,
        index.files.len(),
        index.postings.len(),
        built_at,
        duration_ms,
        generation,
        postings.len,
        postings.crc32,
        lookup.len,
        files_txt.len,
        files_txt.crc32,
    );
    let mut meta_file = StagedFile::create(index_dir, "meta.json")?;
    meta_file.write_all(meta.as_bytes())?;
    let meta_file = meta_file.finish()?;

    // 6. Publish: rename everything under the exclusive publish lock.
    let mut staged = vec![postings, lookup, files_txt];
    if let Some(fm) = filemeta {
        staged.push(fm);
    }
    staged.push(meta_file);
    publish(index_dir, staged)
}

// ---------------------------------------------------------------------------
// Reader (mmap'd)
// ---------------------------------------------------------------------------

/// An mmap'd index for fast search lookups.
pub struct MappedIndex {
    lookup_mmap: Mmap,
    postings_mmap: Option<Mmap>,
    files: Vec<String>,
    num_entries: u64,
    /// Format version (1 = no masks, 2 = with bloom masks, 3 = no masks v3).
    version: u32,
}

impl MappedIndex {
    /// Open an existing index from the `.ngi/` directory.
    ///
    /// Holds the shared publish lock while it opens and validates the files, so
    /// a concurrent writer cannot swap generations under it. Any mismatch
    /// against the meta.json manifest returns `IndexIncoherent`.
    pub fn open(index_dir: &Path) -> Result<Self> {
        let _guard = publish_lock_shared(index_dir)?;
        let manifest = read_manifest(index_dir)?;

        let lookup_file = fs::File::open(index_dir.join("lookup.ngi"))
            .map_err(|e| IndexIncoherent(format!("failed to open lookup.ngi: {e}")))?;
        let postings_file = fs::File::open(index_dir.join("postings.ngi"))
            .map_err(|e| IndexIncoherent(format!("failed to open postings.ngi: {e}")))?;

        // Check sizes against the manifest before mapping: a 0-byte file
        // cannot be mmapped and must still count as incoherent, not an I/O error.
        let lookup_len = lookup_file
            .metadata()
            .map_err(|e| IndexIncoherent(format!("failed to stat lookup.ngi: {e}")))?
            .len();
        if lookup_len != manifest.lookup_len {
            return Err(IndexIncoherent(format!(
                "lookup.ngi is {lookup_len} bytes, manifest says {}",
                manifest.lookup_len
            ))
            .into());
        }
        let postings_len = postings_file
            .metadata()
            .map_err(|e| IndexIncoherent(format!("failed to stat postings.ngi: {e}")))?
            .len();
        if postings_len != manifest.postings_len {
            return Err(IndexIncoherent(format!(
                "postings.ngi is {postings_len} bytes, manifest says {}",
                manifest.postings_len
            ))
            .into());
        }
        if (lookup_len as usize) < HEADER_SIZE {
            return Err(IndexIncoherent("lookup.ngi too small for header".into()).into());
        }

        // SAFETY: read-only mapping of files we control
        let lookup_mmap = unsafe { Mmap::map(&lookup_file) }
            .map_err(|e| IndexIncoherent(format!("failed to map lookup.ngi: {e}")))?;
        let postings_mmap = if postings_len > 0 {
            Some(
                unsafe { Mmap::map(&postings_file) }
                    .map_err(|e| IndexIncoherent(format!("failed to map postings.ngi: {e}")))?,
            )
        } else {
            None
        };

        // Validate header
        if lookup_mmap.len() < HEADER_SIZE {
            return Err(IndexIncoherent("lookup.ngi too small for header".into()).into());
        }
        if lookup_mmap[0..4] != MAGIC {
            return Err(IndexIncoherent("invalid magic bytes in lookup.ngi".into()).into());
        }
        let version = u32::from_le_bytes(lookup_mmap[4..8].try_into()?);
        if version != VERSION
            && version != VERSION_V1
            && version != VERSION_V2
            && version != VERSION_V3
        {
            return Err(IndexIncoherent(format!("unsupported index version: {version}")).into());
        }
        let num_entries = u64::from_le_bytes(lookup_mmap[8..16].try_into()?);

        let expected_size = HEADER_SIZE + (num_entries as usize) * ENTRY_SIZE;
        if lookup_mmap.len() < expected_size {
            return Err(IndexIncoherent(format!(
                "lookup.ngi truncated: expected at least {expected_size} bytes, got {}",
                lookup_mmap.len()
            ))
            .into());
        }

        // Load file list
        let files_bytes = fs::read(index_dir.join("files.txt"))
            .map_err(|e| IndexIncoherent(format!("failed to read files.txt: {e}")))?;

        // Coherence: every file must belong to the manifest's generation.
        if version != VERSION {
            return Err(IndexIncoherent(format!(
                "lookup.ngi is format v{version}; manifest requires v{VERSION}"
            ))
            .into());
        }
        let header_gen = u64::from_le_bytes(lookup_mmap[24..32].try_into()?);
        if header_gen != manifest.generation {
            return Err(IndexIncoherent(format!(
                "lookup.ngi generation {header_gen} != meta.json gen {}",
                manifest.generation
            ))
            .into());
        }
        let postings_crc = match &postings_mmap {
            Some(m) => crc32fast::hash(&m[..]),
            None => crc32fast::hash(&[]),
        };
        if postings_crc != manifest.postings_crc32 {
            return Err(IndexIncoherent("postings.ngi checksum mismatch".into()).into());
        }
        if files_bytes.len() as u64 != manifest.files_txt_len
            || crc32fast::hash(&files_bytes) != manifest.files_txt_crc32
        {
            return Err(IndexIncoherent("files.txt does not match manifest".into()).into());
        }

        let files_content = String::from_utf8(files_bytes)
            .map_err(|e| IndexIncoherent(format!("files.txt is not UTF-8: {e}")))?;
        let files: Vec<String> = if files_content.is_empty() {
            Vec::new()
        } else {
            files_content.lines().map(String::from).collect()
        };

        Ok(MappedIndex {
            lookup_mmap,
            postings_mmap,
            files,
            num_entries,
            version,
        })
    }

    /// Look up an n-gram hash, return the list of file IDs.
    pub fn lookup(&self, hash: u64) -> Option<Vec<u32>> {
        let n = self.num_entries as usize;
        if n == 0 {
            return None;
        }

        // Binary search over sorted entries in the mmap
        let mut lo: usize = 0;
        let mut hi: usize = n;

        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let base = HEADER_SIZE + mid * ENTRY_SIZE;
            let entry_hash =
                u64::from_le_bytes(self.lookup_mmap[base..base + 8].try_into().ok()?);

            match entry_hash.cmp(&hash) {
                Ordering::Equal => {
                    let post_offset = u32::from_le_bytes(
                        self.lookup_mmap[base + 8..base + 12].try_into().ok()?,
                    ) as usize;
                    let post_length = u32::from_le_bytes(
                        self.lookup_mmap[base + 12..base + 16].try_into().ok()?,
                    ) as usize;

                    let postings_mmap = self.postings_mmap.as_ref()?;
                    if post_offset + post_length > postings_mmap.len() {
                        return None;
                    }
                    let data = &postings_mmap[post_offset..post_offset + post_length];
                    return if self.version == VERSION_V2 {
                        decode_posting_list_v2(data).ok()
                    } else {
                        decode_posting_list(data).ok()
                    };
                }
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
            }
        }

        None
    }

    /// Get the file path for a file ID.
    pub fn file_path(&self, file_id: u32) -> Option<&str> {
        self.files.get(file_id as usize).map(|s| s.as_str())
    }

    /// Number of indexed files.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Number of unique n-grams.
    pub fn ngram_count(&self) -> u64 {
        self.num_entries
    }

    /// Get the list of all indexed file paths.
    pub fn file_list(&self) -> &[String] {
        &self.files
    }

    /// Iterate over all (hash, file_id_list) entries in the index.
    /// Used by incremental reindex to preserve unchanged entries.
    pub fn all_postings(&self) -> Vec<(u64, Vec<u32>)> {
        let n = self.num_entries as usize;
        let mut result = Vec::with_capacity(n);
        for i in 0..n {
            let base = HEADER_SIZE + i * ENTRY_SIZE;
            let hash = u64::from_le_bytes(
                self.lookup_mmap[base..base + 8].try_into().unwrap(),
            );
            let post_offset = u32::from_le_bytes(
                self.lookup_mmap[base + 8..base + 12].try_into().unwrap(),
            ) as usize;
            let post_length = u32::from_le_bytes(
                self.lookup_mmap[base + 12..base + 16].try_into().unwrap(),
            ) as usize;
            let file_ids = match &self.postings_mmap {
                Some(mmap) if post_offset + post_length <= mmap.len() => {
                    let data = &mmap[post_offset..post_offset + post_length];
                    if self.version == VERSION_V2 {
                        decode_posting_list_v2(data).unwrap_or_default()
                    } else {
                        decode_posting_list(data).unwrap_or_default()
                    }
                }
                _ => Vec::new(),
            };
            result.push((hash, file_ids));
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::{InMemoryIndex, IndexStats};
    use std::collections::HashMap;
    use std::time::Duration;
    use tempfile::TempDir;

    fn make_stats(file_count: usize, ngram_count: usize) -> IndexStats {
        IndexStats {
            file_count,
            ngram_count,
            total_ngrams: ngram_count,
            build_duration: Duration::from_millis(1),
            skipped_binary: 0,
            skipped_large: 0,
            skipped_errors: 0,
        }
    }

    // -- Varint --

    #[test]
    fn varint_roundtrip() {
        for v in [0u32, 1, 127, 128, 16383, 16384, u32::MAX] {
            let mut buf = Vec::new();
            encode_varint(v, &mut buf);
            let (decoded, consumed) = decode_varint(&buf).unwrap();
            assert_eq!(decoded, v);
            assert_eq!(consumed, buf.len());
        }
    }

    #[test]
    fn varint_encoding_size() {
        // Single byte for 0..=127
        let mut buf = Vec::new();
        encode_varint(127, &mut buf);
        assert_eq!(buf.len(), 1);

        // Two bytes for 128
        buf.clear();
        encode_varint(128, &mut buf);
        assert_eq!(buf.len(), 2);

        // Five bytes for u32::MAX
        buf.clear();
        encode_varint(u32::MAX, &mut buf);
        assert_eq!(buf.len(), 5);
    }

    // -- Posting list --

    #[test]
    fn posting_list_roundtrip() {
        let cases: Vec<Vec<u32>> = vec![
            vec![3, 8, 9, 21],
            vec![],
            vec![42],
            vec![0, 100_000, 200_000],
            vec![0, 1, 2, 3, 4, 5],
        ];
        for file_ids in &cases {
            let encoded = encode_posting_list(file_ids);
            let decoded = decode_posting_list(&encoded).unwrap();
            assert_eq!(&decoded, file_ids);
        }
    }

    #[test]
    fn posting_list_large_gaps() {
        let file_ids = vec![0, 1_000_000, 2_000_000, 2_000_001];
        let encoded = encode_posting_list(&file_ids);
        let decoded = decode_posting_list(&encoded).unwrap();
        assert_eq!(decoded, file_ids);
    }

    // -- Write then read --

    #[test]
    fn write_then_read_basic() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");

        let mut postings = HashMap::new();
        postings.insert(100u64, vec![0u32, 1, 2]);
        postings.insert(200u64, vec![1u32, 3]);
        postings.insert(300u64, vec![0u32]);

        let index = InMemoryIndex {
            files: vec![
                "src/main.rs".into(),
                "src/lib.rs".into(),
                "README.md".into(),
                "Cargo.toml".into(),
            ],
            postings: postings.clone(),
            stats: make_stats(4, 3),
        };

        write_index(&index, &index_dir, dir.path()).unwrap();
        let mapped = MappedIndex::open(&index_dir).unwrap();

        let r100 = mapped.lookup(100).unwrap();
        assert_eq!(r100, vec![0u32, 1, 2]);
        let r200 = mapped.lookup(200).unwrap();
        assert_eq!(r200, vec![1u32, 3]);
        let r300 = mapped.lookup(300).unwrap();
        assert_eq!(r300, vec![0u32]);

        assert_eq!(mapped.file_count(), 4);
        assert_eq!(mapped.ngram_count(), 3);
    }

    #[test]
    fn write_then_read_empty_index() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");

        let index = InMemoryIndex {
            files: Vec::new(),
            postings: HashMap::new(),
            stats: make_stats(0, 0),
        };

        write_index(&index, &index_dir, dir.path()).unwrap();
        let mapped = MappedIndex::open(&index_dir).unwrap();

        assert!(mapped.lookup(42).is_none());
        assert_eq!(mapped.file_count(), 0);
        assert_eq!(mapped.ngram_count(), 0);
    }

    // -- Binary search correctness --

    #[test]
    fn binary_search_many_ngrams() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");

        let mut postings = HashMap::new();
        for i in 0u64..1000 {
            let fid = (i % 10) as u32;
            postings.insert(i * 7 + 13, vec![fid]);
        }

        let index = InMemoryIndex {
            files: (0..10).map(|i| format!("file_{i}.txt")).collect(),
            postings: postings.clone(),
            stats: make_stats(10, 1000),
        };

        write_index(&index, &index_dir, dir.path()).unwrap();
        let mapped = MappedIndex::open(&index_dir).unwrap();

        for (&hash, expected) in &postings {
            let result = mapped.lookup(hash).expect(&format!("hash {hash} not found"));
            assert_eq!(&result, expected, "mismatch for hash {hash}");
        }
    }

    // -- Missing hash --

    #[test]
    fn missing_hash_returns_none() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");

        let mut postings = HashMap::new();
        postings.insert(42u64, vec![0u32]);

        let index = InMemoryIndex {
            files: vec!["a.txt".into()],
            postings,
            stats: make_stats(1, 1),
        };

        write_index(&index, &index_dir, dir.path()).unwrap();
        let mapped = MappedIndex::open(&index_dir).unwrap();

        assert!(mapped.lookup(0).is_none());
        assert!(mapped.lookup(999).is_none());
        assert!(mapped.lookup(u64::MAX).is_none());
    }

    // -- file_path --

    #[test]
    fn file_path_mapping() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");

        let index = InMemoryIndex {
            files: vec!["src/main.rs".into(), "README.md".into()],
            postings: HashMap::new(),
            stats: make_stats(2, 0),
        };

        write_index(&index, &index_dir, dir.path()).unwrap();
        let mapped = MappedIndex::open(&index_dir).unwrap();

        assert_eq!(mapped.file_path(0), Some("src/main.rs"));
        assert_eq!(mapped.file_path(1), Some("README.md"));
        assert_eq!(mapped.file_path(2), None);
    }

    // -- Integration: build_index → write → read → lookup --

    #[test]
    fn end_to_end_with_real_indexer() {
        use crate::indexer::build_index;

        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("hello.rs"),
            "fn main() { println!(\"hello world\"); }",
        )
        .unwrap();
        fs::write(
            dir.path().join("lib.rs"),
            "pub fn greet() { println!(\"greetings\"); }",
        )
        .unwrap();

        let index = build_index(dir.path(), crate::indexer::DEFAULT_MAX_FILE_SIZE).unwrap();
        let index_dir = dir.path().join(".ngi");
        write_index(&index, &index_dir, dir.path()).unwrap();

        let mapped = MappedIndex::open(&index_dir).unwrap();
        assert_eq!(mapped.file_count(), 2);
        assert!(mapped.ngram_count() > 0);

        // Every hash from the in-memory index should be findable with matching postings
        for (&hash, expected) in &index.postings {
            let result = mapped.lookup(hash).expect(&format!("hash {hash} missing"));
            assert_eq!(&result, expected);
        }
    }

    // -- Filemeta roundtrip --

    #[test]
    fn filemeta_roundtrip() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");
        fs::create_dir_all(&index_dir).unwrap();

        let states = vec![
            FileState { path: "src/main.rs".into(), mtime: 1711000000, size: 4096 },
            FileState { path: "README.md".into(), mtime: 1711000001, size: 256 },
            FileState { path: "dir/deep/file.txt".into(), mtime: 1711000002, size: 0 },
        ];

        write_filemeta(&states, &index_dir).unwrap();
        let loaded = read_filemeta(&index_dir).unwrap();
        assert_eq!(loaded, states);
    }

    #[test]
    fn filemeta_empty() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");
        fs::create_dir_all(&index_dir).unwrap();

        write_filemeta(&[], &index_dir).unwrap();
        let loaded = read_filemeta(&index_dir).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn all_postings_roundtrip() {
        let dir = TempDir::new().unwrap();
        let index_dir = dir.path().join(".ngi");

        let mut postings = HashMap::new();
        postings.insert(100u64, vec![0u32, 1]);
        postings.insert(200u64, vec![2u32]);

        let index = InMemoryIndex {
            files: vec!["a.txt".into(), "b.txt".into(), "c.txt".into()],
            postings: postings.clone(),
            stats: make_stats(3, 2),
        };

        write_index(&index, &index_dir, dir.path()).unwrap();
        let mapped = MappedIndex::open(&index_dir).unwrap();

        let all = mapped.all_postings();
        assert_eq!(all.len(), 2);

        let all_map: HashMap<u64, Vec<u32>> = all.into_iter().collect();
        assert_eq!(all_map[&100], vec![0u32, 1]);
        assert_eq!(all_map[&200], vec![2u32]);

        assert_eq!(mapped.file_list(), &["a.txt", "b.txt", "c.txt"]);
    }

}
