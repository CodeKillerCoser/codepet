//! Evicted public events only. Each block owns its encoded bytes and expires from its first write.
use super::*;
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub(super) const PAGE_BYTES: usize = 32 * 1024;
const BLOCK_BYTES: usize = 64 * 1024;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(60);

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

struct Block {
    created: Instant,
    entries: Vec<(u64, Box<[u8]>)>,
    bytes: usize,
}
#[derive(Default)]
pub(super) struct Blocks {
    blocks: VecDeque<Block>,
    bytes: usize,
    pub(super) lost_through: u64,
}

impl Blocks {
    fn pop(&mut self) {
        if let Some(block) = self.blocks.pop_front() {
            self.bytes -= block.bytes;
            self.lost_through = self.lost_through.max(block.entries.last().unwrap().0);
        }
    }
    pub(super) fn prune(&mut self, now: Instant) {
        while self
            .blocks
            .front()
            .is_some_and(|b| now.duration_since(b.created) >= TTL)
        {
            self.pop();
        }
    }
    pub(super) fn invalidate(&mut self, sequence: u64) {
        self.blocks.clear();
        self.bytes = 0;
        self.lost_through = sequence;
    }
    pub(super) fn insert(&mut self, event: &gateway::ProtocolEvent, now: Instant) {
        let sequence = protocol_event_sequence(event).expect("assigned cursor");
        if sequence <= self.lost_through {
            return;
        }
        self.prune(now);
        let Some(bytes) = encode(event) else {
            self.invalidate(sequence);
            return;
        };
        let cost = bytes.len() + 2 * std::mem::size_of::<(u64, Box<[u8]>)>();
        if self
            .blocks
            .back()
            .is_none_or(|block| block.bytes + cost > BLOCK_BYTES)
        {
            self.blocks.push_back(Block {
                created: now,
                entries: Vec::new(),
                bytes: 0,
            });
        }
        let block = self.blocks.back_mut().unwrap();
        block.bytes += cost;
        block.entries.push((sequence, bytes));
        self.bytes += cost;
        while self.bytes > CACHE_BYTES {
            self.pop();
        }
    }
    pub(super) fn after(&self, sequence: u64) -> impl Iterator<Item = &(u64, Box<[u8]>)> {
        self.blocks
            .iter()
            .skip_while(move |b| b.entries.last().is_some_and(|e| e.0 <= sequence))
            .flat_map(|b| b.entries.iter())
            .filter(move |e| e.0 > sequence)
    }
}
