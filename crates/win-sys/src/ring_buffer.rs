//! Bounded ring buffer (default 2 MiB) and Windows console encoding auto-decoder.

use std::collections::VecDeque;

use encoding_rs::{IBM866, UTF_8, UTF_16LE, WINDOWS_1251};

pub const DEFAULT_RING_CAP: usize = 2 * 1024 * 1024; // 2 MiB

/// Fixed-memory ring buffer keeping the most recent `capacity` bytes.
pub struct BoundedRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    total_written: u64,
    truncated: bool,
}

impl BoundedRingBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1024);
        Self {
            buf: VecDeque::with_capacity(cap.min(64 * 1024)),
            capacity: cap,
            total_written: 0,
            truncated: false,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_written = self.total_written.saturating_add(data.len() as u64);
        if data.len() >= self.capacity {
            self.buf.clear();
            self.buf.extend(&data[data.len() - self.capacity..]);
            self.truncated = true;
            return;
        }
        let overflow = self
            .buf
            .len()
            .saturating_add(data.len())
            .saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.truncated = true;
        }
        self.buf.extend(data);
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn total_written(&self) -> u64 {
        self.total_written
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn read_tail(&self, max_bytes: usize) -> Vec<u8> {
        let take = self.buf.len().min(max_bytes);
        let skip = self.buf.len() - take;
        self.buf.iter().skip(skip).copied().collect()
    }

    /// Return bytes written since `cursor` (clamping to oldest retained byte if overwritten).
    pub fn drain_unread(&self, cursor: &mut u64, max_bytes: usize) -> Vec<u8> {
        let oldest = self.total_written.saturating_sub(self.buf.len() as u64);
        let start_abs = (*cursor).max(oldest);
        if start_abs >= self.total_written {
            return Vec::new();
        }
        let skip = (start_abs - oldest) as usize;
        let available = self.buf.len().saturating_sub(skip);
        let take = available.min(max_bytes);
        *cursor = start_abs + take as u64;
        self.buf.iter().skip(skip).take(take).copied().collect()
    }
}

/// Decode raw Windows console output (UTF-8 / UTF-16LE / CP866 / CP1251).
///
/// Windows `cmd.exe` defaults to OEM CP866 on Russian systems while PowerShell and
/// modern CLIs emit UTF-8 (or CP1251 in legacy tools).
pub fn decode_console_bytes(bytes: &[u8]) -> (String, &'static str) {
    if bytes.is_empty() {
        return (String::new(), "utf-8");
    }
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        let (cow, _, _) = UTF_8.decode(&bytes[3..]);
        return (cow.into_owned(), "utf-8-bom");
    }
    if bytes.starts_with(b"\xFF\xFE") {
        let (cow, _, _) = UTF_16LE.decode(&bytes[2..]);
        return (cow.into_owned(), "utf-16le");
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), "utf-8");
    }

    let (cp866_cow, _, _) = IBM866.decode(bytes);
    let (cp1251_cow, _, _) = WINDOWS_1251.decode(bytes);

    let score = |s: &str| -> i64 {
        let mut pts = 0i64;
        for ch in s.chars() {
            if ('\u{0410}'..='\u{044F}').contains(&ch) || ch == 'ё' || ch == 'Ё' {
                pts += 2;
            } else if ('\u{2500}'..='\u{257F}').contains(&ch) {
                // Box-drawing characters in CP866 are valid cmd/console output.
                pts += 1;
            }
        }
        pts
    };

    let s866 = score(&cp866_cow);
    let s1251 = score(&cp1251_cow);

    // Prefer CP866 on tie because Russian cmd.exe emits CP866 by default.
    if s866 >= s1251 && s866 > 0 {
        (cp866_cow.into_owned(), "cp866")
    } else if s1251 > 0 {
        (cp1251_cow.into_owned(), "cp1251")
    } else {
        (String::from_utf8_lossy(bytes).into_owned(), "lossy-utf8")
    }
}
