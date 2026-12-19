//! Bounded, lossless result paging. Never rewrite a JSON value or schema.
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 8;
const TTL: Duration = Duration::from_secs(300);
/// An unfinished result nobody has read for this long may be evicted when space is needed.
const ABANDONED: Duration = Duration::from_secs(60);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

// Avoid building an arbitrarily large serialization before checking the limit.
struct BoundedBuffer(Vec<u8>, usize);
impl std::io::Write for BoundedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.1.saturating_sub(self.0.len()) {
            return Err(std::io::Error::other("result exceeds retention budget"));
        }
        let required = self.0.len() + buf.len();
        if required > self.0.capacity() {
            let capacity = required
                .max(self.0.capacity().saturating_mul(2))
                .min(self.1);
            self.0
                .try_reserve_exact(capacity - self.0.len())
                .map_err(std::io::Error::other)?;
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Count only until a record no longer fits; never duplicate a large item.
struct ByteCount(usize, usize);
impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.1.saturating_sub(self.0) {
            return Err(std::io::Error::other("record exceeds page budget"));
        }
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Entry {
    generation: u64,
    id: u64,
    raw: String,
    item_ranges: Option<Vec<(usize, usize)>>,
    created: Instant,
    last_read: Instant,
    next_unread: Option<usize>,
}

/// In-memory results belong to one backend generation. No result is persisted.
pub(super) struct ResultStore {
    entries: Arc<Mutex<VecDeque<Entry>>>,
    generation: u64,
    max_bytes: usize,
}

impl Default for ResultStore {
    fn default() -> Self {
        Self::new(MAX_BYTES)
    }
}

impl ResultStore {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::new())),
            generation: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            max_bytes: max_bytes.max(MAX_BYTES),
        }
    }

    /// Share the gateway-wide retained-data budget without sharing result IDs.
    pub(super) fn next_generation(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            generation: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            max_bytes: self.max_bytes,
        }
    }

    /// Returns whether any retained result was released.
    pub(super) fn reap_expired(&self) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = entries.len();
        entries.retain(|e| e.created.elapsed() < TTL);
        entries.len() < before
    }

    pub(super) fn render(&self, value: &Value, limit: usize) -> Result<String, String> {
        // Serialize one result at a time for this gateway, including during reload.
        // The retained arena and the temporary serialization have separate
        // ceilings; this is not an OS-wide heap cap.
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.created.elapsed() < TTL);
        let mut buffer = BoundedBuffer(Vec::new(), self.max_bytes);
        if serde_json::to_writer(&mut buffer, value).is_err() {
            return Err(page_error(
                "result exceeds retention limit; narrow the requested output",
            ));
        }
        let mut raw = String::from_utf8(buffer.0).expect("JSON serializer emits UTF-8");
        if raw.len() <= limit {
            return Ok(raw);
        }
        if raw.len() > self.max_bytes {
            return Err(json!({"error":"result exceeds retention limit; narrow the requested output","_original_bytes":raw.len(),"_complete":false}).to_string());
        }
        // Store only serialized data and compact offsets. Build offsets once;
        // retrieving a page must not parse or clone the entire original array.
        let mut item_ranges = value.as_array().and_then(|items| {
            if items.len() > self.max_bytes / (8 * std::mem::size_of::<(usize, usize)>()) {
                return None;
            }
            let mut ranges = Vec::with_capacity(items.len());
            let mut offset = 1usize;
            for item in items {
                let mut count = ByteCount(0, limit.saturating_sub(512));
                serde_json::to_writer(&mut count, item).ok()?;
                let length = count.0;
                ranges.push((offset, offset + length));
                offset += length + 1;
            }
            Some(ranges)
        });
        // Indexing is an optimization, not a reason to reject valid data.
        if raw.capacity().saturating_add(
            item_ranges
                .as_ref()
                .map_or(0, |r| r.capacity() * std::mem::size_of::<(usize, usize)>()),
        ) > self.max_bytes
        {
            item_ranges = None;
            raw.shrink_to_fit();
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let mut entry = Entry {
            generation: self.generation,
            id,
            raw,
            item_ranges,
            created: Instant::now(),
            last_read: Instant::now(),
            next_unread: None,
        };
        if entry.retained_bytes() > self.max_bytes {
            return Err(page_error(
                "result exceeds retention limit including index; narrow output",
            ));
        }
        let (first, next) = match page(&entry, 0, limit) {
            Ok(page) => page,
            Err(message) => return Err(page_error(message)),
        };
        entry.next_unread = next;

        // Reserve room without removing any result whose pages are still being read.
        let (active_count, active_bytes) = entries
            .iter()
            .filter(|e| !e.reclaimable())
            .fold((0, 0usize), |(count, bytes), e| {
                (count + 1, bytes + e.retained_bytes())
            });
        let needed = entry.retained_bytes();
        if active_count >= MAX_ENTRIES || active_bytes > self.max_bytes - needed {
            return Err(page_error(
                "result retention is busy; finish paging earlier results to free space",
            ));
        }
        let mut used = entries.iter().map(Entry::retained_bytes).sum::<usize>();
        while entries.len() >= MAX_ENTRIES || used > self.max_bytes - needed {
            let index = entries
                .iter()
                .position(Entry::reclaimable)
                .expect("capacity check guarantees a reclaimable entry");
            used -= entries
                .remove(index)
                .expect("entry exists")
                .retained_bytes();
        }
        entries.push_back(entry);
        Ok(first)
    }

    pub(super) fn retrieve(&self, id: u64, offset: usize, limit: usize) -> Result<String, String> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.created.elapsed() < TTL);
        // Hold the arena lock while formatting so an evicted entry cannot
        // remain pinned outside the shared memory accounting.
        let Some(entry) = entries
            .iter_mut()
            .find(|e| e.id == id && e.generation == self.generation)
        else {
            return Err(page_error(
                "result unavailable: expired, evicted, or catalog generation changed",
            ));
        };
        match page(entry, offset, limit) {
            Ok((text, next)) => {
                entry.last_read = Instant::now();
                // Duplicate and out-of-order reads must not release an unfinished result.
                if entry.next_unread == Some(offset) {
                    entry.next_unread = next;
                }
                Ok(text)
            }
            Err(message) => Err(page_error(message)),
        }
    }
}

impl Drop for ResultStore {
    fn drop(&mut self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|entry| entry.generation != self.generation);
    }
}

impl Entry {
    fn reclaimable(&self) -> bool {
        self.next_unread.is_none() || self.last_read.elapsed() >= ABANDONED
    }

    fn retained_bytes(&self) -> usize {
        self.raw.capacity()
            + self
                .item_ranges
                .as_ref()
                .map_or(0, |r| r.capacity() * std::mem::size_of::<(usize, usize)>())
    }
}

fn page_error(message: &str) -> String {
    json!({"error":message,"_complete":false}).to_string()
}

fn page(
    entry: &Entry,
    offset: usize,
    limit: usize,
) -> Result<(String, Option<usize>), &'static str> {
    let raw = &entry.raw;
    if let Some(ranges) = &entry.item_ranges {
        if offset >= ranges.len() {
            return Err("invalid item offset");
        }
        let mut end = offset;
        let start_byte = ranges[offset].0;
        while end < ranges.len() && ranges[end].1 - start_byte + 2 <= limit.saturating_sub(512) {
            end += 1;
        }
        if end == offset {
            return Err("page budget too small");
        }
        let next = (end < ranges.len()).then_some(end);
        let mut result = json!({
            "_truncated":next.is_some(), "_data_is_fragment":false,
            "_complete":offset==0 && next.is_none(), "_result_id":entry.id,
            "_original_bytes":raw.len(), "_total_items":ranges.len(),
            "_offset":offset, "_returned_items":end-offset,
            "_next_offset":next, "_encoding":"json_array_items",
            "_retrieve":"search query: @result ID OFFSET"
        })
        .to_string();
        result.pop();
        result.push_str(",\"data\":[");
        result.push_str(&raw[start_byte..ranges[end - 1].1]);
        result.push_str("]}");
        debug_assert!(result.len() <= limit);
        return Ok((result, next));
    }
    if offset >= raw.len() || !raw.is_char_boundary(offset) {
        return Err("invalid UTF-8 byte offset");
    }
    // An object/scalar (or array with an oversized record) is opaque JSON text.
    // Each chunk is an exact substring, never a misleading partial JSON object.
    let lo = json_string_page_end(raw, offset, limit.saturating_sub(512));
    if lo == offset {
        return Err("page budget too small");
    }
    let next = (lo < raw.len()).then_some(lo);
    let result = json!({
        "_truncated":next.is_some(), "_data_is_fragment":true,
        "_complete":false, "_result_id":entry.id,
        "_original_bytes":raw.len(), "_offset":offset,
        "_next_offset":next, "_encoding":"utf8_json_text",
        "_retrieve":"search query: @result ID OFFSET; concatenate data strings before parsing",
        "data":&raw[offset..lo]
    })
    .to_string();
    debug_assert!(lo > offset && result.len() <= limit);
    Ok((result, next))
}

// Match serde_json string escaping exactly, without repeatedly allocating
// escaped copies of increasingly large substrings.
fn json_string_page_end(raw: &str, offset: usize, budget: usize) -> usize {
    let mut remaining = budget.saturating_sub(2); // enclosing quotes
    let mut end = offset;
    for c in raw[offset..].chars() {
        let cost = match c {
            '"' | '\\' | '\u{08}' | '\t' | '\n' | '\u{0c}' | '\r' => 2,
            '\u{00}'..='\u{1f}' => 6,
            _ => c.len_utf8(),
        };
        if cost > remaining {
            break;
        }
        remaining -= cost;
        end += c.len_utf8();
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_end_matches_json_serializer_for_every_character_and_budget() {
        let sample: String = (0..=127)
            .map(|n| char::from_u32(n).unwrap())
            .collect::<String>()
            + "é漢😀\n\\";
        for offset in sample.char_indices().map(|(i, _)| i) {
            for budget in 2..=100 {
                let expected = sample[offset..]
                    .char_indices()
                    .map(|(i, _)| offset + i)
                    .chain(std::iter::once(sample.len()))
                    .take_while(|&end| {
                        serde_json::to_string(&sample[offset..end]).unwrap().len() <= budget
                    })
                    .last()
                    .unwrap_or(offset);
                assert_eq!(json_string_page_end(&sample, offset, budget), expected);
            }
        }
    }
    #[test]
    fn serialized_result_budget_is_enforced() {
        let store = ResultStore::default();
        let result: Value = serde_json::from_str(
            &store
                .render(&json!("x".repeat(MAX_BYTES + 1)), 24000)
                .unwrap_err(),
        )
        .unwrap();
        assert!(result.get("error").is_some());
        assert!(store.entries.lock().unwrap().is_empty());
    }
    #[test]
    fn compact_is_lossless() {
        let value = json!({"list":[1,2,3],"text":"hello","null":null,"bool":false});
        let store = ResultStore::default();
        assert_eq!(
            serde_json::from_str::<Value>(&store.render(&value, 24000).unwrap()).unwrap(),
            value
        );
    }
    #[test]
    fn all_records_reassemble_exactly() {
        let value=json!((0..100).map(|n| json!({"id":n,"schema":{"type":"array","items":{"type":"number"}},"description":"漢😀\"\\\n".repeat(100)})).collect::<Vec<_>>());
        let store = ResultStore::default();
        let mut page: Value = serde_json::from_str(&store.render(&value, 4096).unwrap()).unwrap();
        let mut all = Vec::new();
        loop {
            assert!(!page["_data_is_fragment"].as_bool().unwrap());
            all.extend(page["data"].as_array().unwrap().iter().cloned());
            let Some(offset) = page["_next_offset"].as_u64() else {
                break;
            };
            let next = store
                .retrieve(page["_result_id"].as_u64().unwrap(), offset as usize, 4096)
                .unwrap();
            assert!(next.len() <= 4096);
            page = serde_json::from_str(&next).unwrap();
        }
        assert_eq!(Value::Array(all), value);
    }
    #[test]
    fn oversized_object_reassembles_exactly() {
        let value = json!({"important":42,"record":{"text":"漢😀\"\\\n".repeat(5000),"schema":{"type":"array","required":["values"]}}});
        let store = ResultStore::default();
        let mut page: Value = serde_json::from_str(&store.render(&value, 4096).unwrap()).unwrap();
        let mut text = String::new();
        loop {
            assert!(page["_data_is_fragment"].as_bool().unwrap());
            text.push_str(page["data"].as_str().unwrap());
            let Some(offset) = page["_next_offset"].as_u64() else {
                break;
            };
            let next = store
                .retrieve(page["_result_id"].as_u64().unwrap(), offset as usize, 4096)
                .unwrap();
            assert!(next.len() <= 4096);
            page = serde_json::from_str(&next).unwrap();
        }
        assert_eq!(text, value.to_string());
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), value);
    }
    #[test]
    fn reload_generations_share_budget_and_isolate_results() {
        let first = ResultStore::default();
        let next = first.next_generation();
        let value = json!("x".repeat(10 * 1024 * 1024));
        let a: Value = serde_json::from_str(&first.render(&value, 24000).unwrap()).unwrap();
        let aid = a["_result_id"].as_u64().unwrap();
        let other: Value =
            serde_json::from_str(&next.retrieve(aid, 0, 24000).unwrap_err()).unwrap();
        assert!(other.get("error").is_some());
        let b: Value = serde_json::from_str(&next.render(&value, 24000).unwrap_err()).unwrap();
        assert!(b["error"].as_str().unwrap().contains("retention is busy"));
        assert!(!first
            .retrieve(aid, 0, 24000)
            .unwrap()
            .contains("result unavailable"));
        let entries = next.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries.iter().map(|e| e.retained_bytes()).sum::<usize>() <= MAX_BYTES);
        drop(entries);
        drop(first);
        let b: Value = serde_json::from_str(&next.render(&value, 24000).unwrap()).unwrap();
        assert!(b["_result_id"].is_number());
    }

    #[test]
    fn fast_readers_cannot_evict_a_slow_readers_unfinished_result() {
        let store = ResultStore::default();
        let value = json!({"text": "中é".repeat(5000)});
        let slow: Value = serde_json::from_str(&store.render(&value, 4096).unwrap()).unwrap();
        let slow_id = slow["_result_id"].as_u64().unwrap();
        for _ in 0..(MAX_ENTRIES * 3) {
            let mut fast: Value =
                serde_json::from_str(&store.render(&value, 4096).unwrap()).unwrap();
            while let Some(offset) = fast["_next_offset"].as_u64() {
                fast = serde_json::from_str(
                    &store
                        .retrieve(fast["_result_id"].as_u64().unwrap(), offset as usize, 4096)
                        .unwrap(),
                )
                .unwrap();
            }
            assert!(fast.get("error").is_none());
        }
        let mut result = slow;
        let mut raw = result["data"].as_str().unwrap().to_owned();
        while let Some(offset) = result["_next_offset"].as_u64() {
            result = serde_json::from_str(&store.retrieve(slow_id, offset as usize, 4096).unwrap())
                .unwrap();
            raw.push_str(result["data"].as_str().unwrap());
        }
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), value);
    }

    #[test]
    fn abandoned_results_yield_only_when_space_is_needed() {
        let store = ResultStore::default();
        let value = json!("x".repeat(10000));
        let render = || store.render(&value, 4096);
        for _ in 0..MAX_ENTRIES {
            render().unwrap();
        }
        assert!(render().unwrap_err().contains("retention is busy"));
        let oldest = {
            let mut entries = store.entries.lock().unwrap();
            entries[0].last_read = Instant::now().checked_sub(ABANDONED).unwrap();
            entries[0].id
        };
        assert!(render().is_ok());
        assert!(store.retrieve(oldest, 0, 4096).is_err());
        assert_eq!(store.entries.lock().unwrap().len(), MAX_ENTRIES);
        assert!(render().is_err());
    }

    #[test]
    fn result_ids_are_not_valid_in_another_generation() {
        let store = ResultStore::default();
        let page: Value =
            serde_json::from_str(&store.render(&json!("x".repeat(10000)), 4096).unwrap()).unwrap();
        let new = ResultStore::default();
        let response: Value = serde_json::from_str(
            &new.retrieve(page["_result_id"].as_u64().unwrap(), 0, 4096)
                .unwrap_err(),
        )
        .unwrap();
        assert!(response.get("error").is_some());
    }
}
