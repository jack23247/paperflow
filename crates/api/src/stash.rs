//! Uploaded bytes held briefly so a rejected duplicate can be overwritten.
//!
//! A duplicate upload is answered with 409 and a themed page offering to
//! replace the item that is already stored. That page cannot re-send the
//! upload: a browser will not repopulate a `<input type="file">`, so the bytes
//! have to still be here when the button is pressed. They are kept in memory,
//! keyed by the digest of the upload, for [`TTL`] and under a total size cap,
//! and only ever handed back once (`take` removes the entry).
//!
//! This is deliberately not retention of originals. Nothing is written to
//! disk, an entry disappears as soon as it is used or expires, and the cap
//! bounds the total at roughly one upload so a run of rejected duplicates
//! cannot grow the backend's memory without limit.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long stashed bytes stay usable after the upload that produced them.
pub const TTL: Duration = Duration::from_secs(30 * 60);

/// The bytes of one upload, kept until they are used or expire.
#[derive(Debug, Clone)]
pub struct StashedUpload {
    /// The stored item the upload collided with.
    pub slug: String,
    /// That item's `created_at`, the second half of its identity: a slug is
    /// reused once its row is gone, so a confirmation is only trustworthy
    /// while the row at the slug is still the one this entry collided with.
    pub created_at: String,
    /// The uploaded file's name, for documents: re-ingesting needs it for the
    /// format check and the title fallback, and neither is recoverable from
    /// the stored record alone.
    pub filename: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
struct Entry {
    slug: String,
    created_at: String,
    filename: Option<String>,
    bytes: Vec<u8>,
    expires_at: Instant,
}

/// A bounded, short-lived cache of rejected uploads.
///
/// Every method takes the lock only for the duration of a map operation; the
/// bytes are moved out rather than borrowed, so no caller can hold a reference
/// into the stash across a pipeline call.
#[derive(Debug)]
pub struct UploadStash {
    max_bytes: usize,
    inner: Mutex<HashMap<String, Entry>>,
}

impl UploadStash {
    /// A stash holding at most `max_bytes` of uploads in total.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Remember an upload, evicting expired and then oldest entries to stay
    /// under the cap.
    ///
    /// `slug`/`created_at` identify the stored item the upload collided
    /// with: the confirmation must only replace that exact row, never a
    /// later item that reused its slug.
    ///
    /// `false` when the upload alone is larger than the whole cap, in which
    /// case nothing is stored and the caller should not offer a replacement.
    pub fn put(
        &self,
        key: &str,
        slug: &str,
        created_at: &str,
        filename: Option<&str>,
        bytes: Vec<u8>,
    ) -> bool {
        if bytes.len() > self.max_bytes {
            return false;
        }
        let mut inner = self.lock();
        Self::sweep(&mut inner);
        inner.insert(
            key.to_string(),
            Entry {
                slug: slug.to_string(),
                created_at: created_at.to_string(),
                filename: filename.map(str::to_string),
                bytes,
                expires_at: Instant::now() + TTL,
            },
        );
        Self::make_room(self, &mut inner);
        true
    }

    /// Hand back the bytes stashed under `key`, removing the entry.
    ///
    /// Single use on purpose: a replacement that is retried after a failure
    /// must not silently reuse stale bytes, and an entry that lingers would
    /// keep the upload alive past its TTL.
    pub fn take(&self, key: &str) -> Option<StashedUpload> {
        let mut inner = self.lock();
        Self::sweep(&mut inner);
        let entry = inner.remove(key)?;
        Some(StashedUpload {
            slug: entry.slug,
            created_at: entry.created_at,
            filename: entry.filename,
            bytes: entry.bytes,
        })
    }

    /// How many uploads are currently held.
    pub fn len(&self) -> usize {
        let mut inner = self.lock();
        Self::sweep(&mut inner);
        inner.len()
    }

    /// Whether nothing is being held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sweep(inner: &mut HashMap<String, Entry>) {
        let now = Instant::now();
        inner.retain(|_, entry| entry.expires_at > now);
    }

    /// Evict the entries closest to expiring until the total fits the cap.
    ///
    /// Every entry is stamped with the same TTL, so the earliest expiry is
    /// also the oldest upload.
    fn make_room(&self, inner: &mut HashMap<String, Entry>) {
        let total: usize = inner.values().map(|entry| entry.bytes.len()).sum();
        if total <= self.max_bytes {
            return;
        }
        let mut over = total - self.max_bytes;
        let mut oldest: Vec<(String, Instant)> = inner
            .iter()
            .map(|(key, entry)| (key.clone(), entry.expires_at))
            .collect();
        oldest.sort_by_key(|(_, expires_at)| *expires_at);
        for (key, _) in oldest {
            if over == 0 {
                break;
            }
            if let Some(entry) = inner.remove(&key) {
                over = over.saturating_sub(entry.bytes.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stashed_upload_comes_back_once_and_only_once() {
        let stash = UploadStash::new(1024);
        assert!(stash.put("k", "paper-slug", "t0", None, b"pdf".to_vec()));
        assert_eq!(stash.len(), 1);
        let taken = stash.take("k").expect("stashed");
        assert_eq!(taken.slug, "paper-slug");
        assert_eq!(taken.created_at, "t0");
        assert_eq!(taken.bytes, b"pdf");
        assert_eq!(stash.len(), 0, "taking consumes the entry");
        assert!(stash.take("k").is_none());
    }

    #[test]
    fn an_unknown_key_has_nothing_to_take() {
        let stash = UploadStash::new(1024);
        assert!(stash.take("missing").is_none());
    }

    #[test]
    fn a_document_keeps_the_name_it_was_uploaded_as() {
        let stash = UploadStash::new(1024);
        assert!(stash.put("k", "slug", "t0", Some("notes.docx"), b"x".to_vec()));
        let taken = stash.take("k").expect("stashed");
        assert_eq!(
            taken.filename.as_deref(),
            Some("notes.docx"),
            "re-ingesting a document needs its original name"
        );
    }

    #[test]
    fn an_upload_larger_than_the_whole_cap_is_not_stashed() {
        let stash = UploadStash::new(4);
        assert!(!stash.put("k", "slug", "t0", None, b"too long".to_vec()));
        assert_eq!(stash.len(), 0);
    }

    #[test]
    fn the_cap_evicts_the_oldest_upload() {
        let stash = UploadStash::new(30);
        assert!(stash.put("a", "s", "t0", None, vec![b'a'; 10]));
        assert!(stash.put("b", "s", "t0", None, vec![b'b'; 10]));
        assert!(stash.put("c", "s", "t0", None, vec![b'c'; 10]));
        assert!(
            stash.put("d", "s", "t0", None, vec![b'd'; 10]),
            "fits after evicting"
        );
        assert_eq!(stash.len(), 3);
        assert!(stash.take("a").is_none(), "the oldest was evicted");
        assert!(stash.take("d").is_some());
    }

    #[test]
    fn replacing_a_key_does_not_double_count_it() {
        let stash = UploadStash::new(20);
        assert!(stash.put("k", "s", "t0", None, vec![b'a'; 10]));
        assert!(stash.put("k", "s", "t1", None, vec![b'b'; 10]));
        assert_eq!(stash.len(), 1);
        let taken = stash.take("k").expect("stashed");
        assert_eq!(taken.bytes, vec![b'b'; 10]);
        assert_eq!(taken.created_at, "t1");
    }
}
