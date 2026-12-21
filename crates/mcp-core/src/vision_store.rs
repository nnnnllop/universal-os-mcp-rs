//! In-memory LRU-bounded temporary image store served at `/_vision/{token}`.
//!
//! Uses 128-bit CSPRNG URL-safe tokens (22 chars, unpadded base64url) so image
//! links can be safely fetched by multimodal AI clients without the MCP Bearer token.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use rand::RngCore;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VisionStoreError {
    #[error("item size ({size} bytes) exceeds store memory limit ({limit} bytes)")]
    ItemTooLarge { size: usize, limit: usize },
    #[error("vision store mutex poisoned")]
    LockPoisoned,
}

#[derive(Debug, Clone)]
pub struct VisionItem {
    pub data: Bytes,
    pub mime: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Copy)]
pub struct VisionStats {
    pub items: usize,
    pub used_bytes: usize,
    pub max_bytes: usize,
}

struct Inner {
    entries: HashMap<String, VisionItem>,
    /// Front = least recently used, Back = most recently used.
    lru: VecDeque<String>,
    used_bytes: usize,
}

pub struct VisionStore {
    inner: Mutex<Inner>,
    max_bytes: usize,
    default_ttl: Duration,
}

impl VisionStore {
    pub fn new(max_bytes: usize, default_ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                lru: VecDeque::new(),
                used_bytes: 0,
            }),
            max_bytes: max_bytes.max(1),
            default_ttl,
        }
    }

    pub fn from_mb(max_mb: usize, ttl_secs: u64) -> Self {
        Self::new(
            max_mb.max(1).saturating_mul(1024 * 1024),
            Duration::from_secs(ttl_secs.clamp(30, 3600)),
        )
    }

    fn evict_expired(inner: &mut Inner, now: Instant) {
        let expired: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, item)| item.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(item) = inner.entries.remove(&key) {
                inner.used_bytes = inner.used_bytes.saturating_sub(item.data.len());
            }
            inner.lru.retain(|k| k != &key);
        }
    }

    /// Insert an image payload and return its 128-bit CSPRNG URL-safe token.
    pub fn put(
        &self,
        data: Vec<u8>,
        mime: impl Into<String>,
        ttl_override: Option<Duration>,
    ) -> Result<String, VisionStoreError> {
        let size = data.len();
        if size > self.max_bytes {
            return Err(VisionStoreError::ItemTooLarge {
                size,
                limit: self.max_bytes,
            });
        }

        let mut token_bytes = [0u8; 16]; // 128-bit CSPRNG
        rand::rng().fill_bytes(&mut token_bytes);
        let token = URL_SAFE_NO_PAD.encode(token_bytes);
        let now = Instant::now();
        let ttl = ttl_override.unwrap_or(self.default_ttl);

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| VisionStoreError::LockPoisoned)?;
        Self::evict_expired(&mut inner, now);

        while inner.used_bytes.saturating_add(size) > self.max_bytes {
            let Some(oldest) = inner.lru.pop_front() else {
                break;
            };
            if let Some(removed) = inner.entries.remove(&oldest) {
                inner.used_bytes = inner.used_bytes.saturating_sub(removed.data.len());
            }
        }

        inner.entries.insert(
            token.clone(),
            VisionItem {
                data: Bytes::from(data),
                mime: mime.into(),
                expires_at: now + ttl,
            },
        );
        inner.lru.push_back(token.clone());
        inner.used_bytes = inner.used_bytes.saturating_add(size);
        Ok(token)
    }

    /// Retrieve an item if valid and unexpired, promoting it to MRU position.
    pub fn get(&self, token: &str) -> Option<VisionItem> {
        let now = Instant::now();
        let mut inner = self.inner.lock().ok()?;
        Self::evict_expired(&mut inner, now);
        let item = inner.entries.get(token)?.clone();
        if let Some(pos) = inner.lru.iter().position(|k| k == token) {
            inner.lru.remove(pos);
            inner.lru.push_back(token.to_string());
        }
        Some(item)
    }

    pub fn stats(&self) -> VisionStats {
        let now = Instant::now();
        if let Ok(mut inner) = self.inner.lock() {
            Self::evict_expired(&mut inner, now);
            return VisionStats {
                items: inner.entries.len(),
                used_bytes: inner.used_bytes,
                max_bytes: self.max_bytes,
            };
        }
        VisionStats {
            items: 0,
            used_bytes: 0,
            max_bytes: self.max_bytes,
        }
    }
}
