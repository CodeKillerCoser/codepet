//! Disk-backed segmented event cache for evicted public events.
//! Uses sequential append-only segment files with OS page cache + CRC32 integrity
//! and a tiny in-memory sparse index so large replay windows do not bloat Rust heap.
use super::*;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const PAGE_BYTES: usize = 32 * 1024;
pub(super) const DEFAULT_SEGMENT_BYTES: usize = 16 * 1024 * 1024;
pub(super) const DEFAULT_CACHE_BYTES: usize = 256 * 1024 * 1024;
pub(super) const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);
const SPARSE_INDEX_STRIDE: usize = 32;
const RECORD_HEADER_BYTES: usize = 16; // seq(8) + len(4) + crc32(4)

static NEXT_CACHE_RUN_ID: AtomicU64 = AtomicU64::new(1);

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc as u8) ^ b) as usize];
    }
    !crc
}

#[derive(Clone, Debug)]
pub(super) struct DiskCacheConfig {
    pub(super) root_dir: Option<PathBuf>,
    pub(super) segment_bytes: usize,
    pub(super) max_bytes: usize,
    pub(super) ttl: Duration,
}

impl Default for DiskCacheConfig {
    fn default() -> Self {
        Self {
            root_dir: None,
            segment_bytes: DEFAULT_SEGMENT_BYTES,
            max_bytes: DEFAULT_CACHE_BYTES,
            ttl: DEFAULT_TTL,
        }
    }
}

struct BoundedWriter(Vec<u8>);
impl Write for BoundedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > PAGE_BYTES - self.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "event exceeds page",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(event: &gateway::ProtocolEvent) -> Option<Box<[u8]>> {
    let mut writer = BoundedWriter(Vec::new());
    serde_json::to_writer(&mut writer, event).ok()?;
    Some(writer.0.into_boxed_slice())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Visit {
    Continue,
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadOutcome {
    Ok,
    Corrupted,
}

struct Segment {
    #[allow(dead_code)]
    id: u64,
    path: PathBuf,
    file: File,
    created: Instant,
    first_seq: u64,
    last_seq: u64,
    count: usize,
    bytes: usize,
    sparse_index: Vec<(u64, u64)>,
}

impl Segment {
    fn create(dir: &Path, id: u64, first_seq: u64, now: Instant) -> io::Result<Self> {
        let path = dir.join(format!("seg-{id:08}.log"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        Ok(Self {
            id,
            path,
            file,
            created: now,
            first_seq,
            last_seq: first_seq,
            count: 0,
            bytes: 0,
            sparse_index: Vec::new(),
        })
    }

    fn append(&mut self, seq: u64, payload: &[u8]) -> io::Result<usize> {
        let offset = self.bytes as u64;
        let len = payload.len() as u32;
        let checksum = crc32(payload);
        let mut record = Vec::with_capacity(RECORD_HEADER_BYTES + payload.len());
        record.extend_from_slice(&seq.to_le_bytes());
        record.extend_from_slice(&len.to_le_bytes());
        record.extend_from_slice(&checksum.to_le_bytes());
        record.extend_from_slice(payload);
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&record)?;
        if self.count % SPARSE_INDEX_STRIDE == 0 {
            self.sparse_index.push((seq, offset));
        }
        if self.count == 0 {
            self.first_seq = seq;
        }
        self.last_seq = seq;
        self.count += 1;
        self.bytes += record.len();
        Ok(record.len())
    }

    fn start_offset_for(&self, after: u64) -> u64 {
        let idx = self.sparse_index.partition_point(|(seq, _)| *seq <= after);
        if idx == 0 {
            0
        } else {
            self.sparse_index[idx - 1].1
        }
    }
}

pub(super) struct Blocks {
    config: DiskCacheConfig,
    run_dir: Option<PathBuf>,
    next_segment_id: u64,
    segments: VecDeque<Segment>,
    bytes: usize,
    pub(super) lost_through: u64,
}

impl Default for Blocks {
    fn default() -> Self {
        Self::new(DiskCacheConfig::default())
    }
}

impl Drop for Blocks {
    fn drop(&mut self) {
        // Close all file handles before removing the cache directory (required on Windows).
        self.segments.clear();
        if let Some(dir) = self.run_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Blocks {
    pub(super) fn new(config: DiskCacheConfig) -> Self {
        Self {
            config,
            run_dir: None,
            next_segment_id: 1,
            segments: VecDeque::new(),
            bytes: 0,
            lost_through: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn run_dir(&self) -> Option<&Path> {
        self.run_dir.as_deref()
    }

    #[cfg(test)]
    pub(super) fn segment_paths(&self) -> Vec<PathBuf> {
        self.segments.iter().map(|seg| seg.path.clone()).collect()
    }

    fn ensure_run_dir(&mut self) -> io::Result<PathBuf> {
        if let Some(dir) = &self.run_dir {
            return Ok(dir.clone());
        }
        let base = self
            .config
            .root_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("codepet-event-cache"));
        fs::create_dir_all(&base)?;
        let pid = std::process::id();
        prune_stale_run_dirs(&base, pid);
        let run_id = NEXT_CACHE_RUN_ID.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let dir = base.join(format!("run-{pid}-{ts}-{run_id}"));
        fs::create_dir_all(&dir)?;
        self.run_dir = Some(dir.clone());
        Ok(dir)
    }

    fn pop(&mut self) {
        if let Some(segment) = self.segments.pop_front() {
            self.bytes = self.bytes.saturating_sub(segment.bytes);
            self.lost_through = self.lost_through.max(segment.last_seq);
            let path = segment.path;
            drop(segment.file);
            let _ = fs::remove_file(path);
        }
    }

    pub(super) fn prune(&mut self, now: Instant) {
        while self
            .segments
            .front()
            .is_some_and(|seg| now.duration_since(seg.created) >= self.config.ttl)
        {
            self.pop();
        }
    }

    pub(super) fn invalidate(&mut self, sequence: u64) {
        while let Some(segment) = self.segments.pop_front() {
            let path = segment.path;
            drop(segment.file);
            let _ = fs::remove_file(path);
        }
        self.bytes = 0;
        self.lost_through = self.lost_through.max(sequence);
    }

    pub(super) fn insert(&mut self, event: &gateway::ProtocolEvent, now: Instant) {
        let sequence = protocol_event_sequence(event).expect("assigned cursor");
        if sequence <= self.lost_through {
            return;
        }
        self.prune(now);
        let Some(payload) = encode(event) else {
            self.invalidate(sequence);
            return;
        };
        let record_bytes = RECORD_HEADER_BYTES + payload.len();
        let roll_age = self.config.ttl / 2;
        let need_new_segment = self.segments.back().is_none_or(|seg| {
            seg.bytes + record_bytes > self.config.segment_bytes
                || (!roll_age.is_zero() && now.duration_since(seg.created) >= roll_age)
        });
        if need_new_segment {
            let dir = match self.ensure_run_dir() {
                Ok(dir) => dir,
                Err(_) => {
                    self.invalidate(sequence);
                    return;
                }
            };
            let id = self.next_segment_id;
            self.next_segment_id += 1;
            match Segment::create(&dir, id, sequence, now) {
                Ok(segment) => self.segments.push_back(segment),
                Err(_) => {
                    self.invalidate(sequence);
                    return;
                }
            }
        }
        let written = {
            let segment = self.segments.back_mut().expect("active segment");
            segment.append(sequence, &payload)
        };
        match written {
            Ok(written_bytes) => {
                self.bytes += written_bytes;
                while self.bytes > self.config.max_bytes {
                    self.pop();
                }
            }
            Err(_) => {
                self.invalidate(sequence);
            }
        }
    }

    pub(super) fn read_after(
        &mut self,
        after: u64,
        head: u64,
        mut visit: impl FnMut(u64, Box<[u8]>) -> Visit,
    ) -> ReadOutcome {
        let start_seg = self.segments.partition_point(|seg| seg.last_seq <= after);
        let mut header = [0u8; RECORD_HEADER_BYTES];
        for seg_idx in start_seg..self.segments.len() {
            let segment = &mut self.segments[seg_idx];
            if segment.first_seq > head {
                break;
            }
            let mut pos = segment.start_offset_for(after);
            let limit = segment.bytes as u64;
            if segment.file.seek(SeekFrom::Start(pos)).is_err() {
                let last = segment.last_seq;
                self.invalidate(last);
                return ReadOutcome::Corrupted;
            }
            while pos < limit {
                if limit - pos < RECORD_HEADER_BYTES as u64 {
                    let last = segment.last_seq;
                    self.invalidate(last);
                    return ReadOutcome::Corrupted;
                }
                if segment.file.read_exact(&mut header).is_err() {
                    let last = segment.last_seq;
                    self.invalidate(last);
                    return ReadOutcome::Corrupted;
                }
                let seq = u64::from_le_bytes(header[0..8].try_into().unwrap());
                let len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
                let expected_crc = u32::from_le_bytes(header[12..16].try_into().unwrap());
                pos += RECORD_HEADER_BYTES as u64;
                if len > PAGE_BYTES || (len as u64) > limit - pos {
                    let last = segment.last_seq;
                    self.invalidate(last);
                    return ReadOutcome::Corrupted;
                }
                let mut payload = vec![0u8; len];
                if segment.file.read_exact(&mut payload).is_err() {
                    let last = segment.last_seq;
                    self.invalidate(last);
                    return ReadOutcome::Corrupted;
                }
                pos += len as u64;
                if crc32(&payload) != expected_crc {
                    let last = segment.last_seq;
                    self.invalidate(last);
                    return ReadOutcome::Corrupted;
                }
                if seq <= after {
                    continue;
                }
                if seq > head {
                    return ReadOutcome::Ok;
                }
                if visit(seq, payload.into_boxed_slice()) == Visit::Stop {
                    return ReadOutcome::Ok;
                }
            }
        }
        ReadOutcome::Ok
    }
}

/// Remove stale cache directories left behind by previous Host runs (different PID, older than 60s).
fn prune_stale_run_dirs(base: &Path, current_pid: u32) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let current_prefix = format!("run-{current_pid}-");
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("run-") || name.starts_with(&current_prefix) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_none_or(|age| age >= Duration::from_secs(60));
        if stale {
            let _ = fs::remove_dir_all(path);
        }
    }
}
