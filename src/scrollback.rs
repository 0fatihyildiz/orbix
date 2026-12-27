//! Bounded raw-output ring per pane, addressed by byte offset.
//!
//! Every byte a PTY emits is appended with a monotonically increasing 64-bit
//! offset counted from the pane's start. `[scrollback] max_bytes` bounds the
//! retained bytes; once the bound is reached the oldest bytes are dropped while
//! offsets keep growing, so a cursor stays valid across the drop and a reader
//! learns from `truncated_before` that older output is gone. No client has to
//! be attached: the PTY reader thread appends.
//!
//! Offsets restart at 0 for a pane created after a server restart or handoff;
//! they are a property of this server's view of the pane.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

static MAX_BYTES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_BYTES);

/// The ring capacity for panes spawned from now on; set when the app loads
/// its config.
pub(crate) fn set_max_bytes(max_bytes: usize) {
    MAX_BYTES.store(max_bytes, Ordering::Release);
}

pub(crate) fn max_bytes() -> usize {
    MAX_BYTES.load(Ordering::Acquire)
}

/// What one `pane.scrollback` read returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScrollbackRead {
    pub text: String,
    /// Offset of the first returned byte.
    pub start_offset: u64,
    /// Cursor for the next read: every retained byte before it is in `text`.
    pub end_offset: u64,
    /// Output older than `start_offset` existed but is not in `text`.
    pub truncated_before: bool,
}

#[derive(Debug, Default)]
struct Inner {
    buf: VecDeque<u8>,
    /// Total bytes ever appended, including dropped ones.
    end_offset: u64,
}

#[derive(Debug)]
pub(crate) struct ScrollbackRing {
    max_bytes: usize,
    inner: Mutex<Inner>,
}

impl ScrollbackRing {
    /// `0` retains nothing; offsets still advance.
    pub(crate) fn new(max_bytes: usize) -> Self {
        let buf = if max_bytes == 0 {
            VecDeque::new()
        } else {
            VecDeque::with_capacity(max_bytes)
        };
        Self {
            max_bytes,
            inner: Mutex::new(Inner { buf, end_offset: 0 }),
        }
    }

    pub(crate) fn for_current_config() -> Self {
        Self::new(max_bytes())
    }

    pub(crate) fn append(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.end_offset = inner.end_offset.saturating_add(bytes.len() as u64);
        if self.max_bytes == 0 {
            return;
        }
        // Free the front before extending so the deque never outgrows its
        // first allocation.
        let over = inner
            .buf
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.max_bytes);
        if over > 0 {
            let front = over.min(inner.buf.len());
            inner.buf.drain(..front);
        }
        inner.buf.extend(bytes);
        // A single read larger than the whole ring keeps only its tail.
        let overflow = inner.buf.len().saturating_sub(self.max_bytes);
        if overflow > 0 {
            inner.buf.drain(..overflow);
        }
    }

    /// The cursor for the next read: the end of the retained output, before
    /// any multi-byte character the pane is still writing.
    pub(crate) fn end_offset(&self) -> u64 {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tail = incomplete_utf8_tail(inner.buf.iter().rev().take(3));
        inner.end_offset - tail as u64
    }

    /// Output from `since` (the oldest retained byte when omitted), optionally
    /// only its last `lines` lines. Text starts on a character boundary and
    /// ends before an incomplete trailing character, so consecutive reads with
    /// the returned cursor reassemble exactly what the pane wrote.
    pub(crate) fn read(&self, since: Option<u64>, lines: Option<u32>) -> ScrollbackRead {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let requested = since.unwrap_or(0);
        let oldest = inner.end_offset - inner.buf.len() as u64;
        let tail = incomplete_utf8_tail(inner.buf.iter().rev().take(3));
        let stop = inner.end_offset - tail as u64;
        let mut start = requested.max(oldest);
        if start >= stop {
            let cursor = start.max(stop);
            return ScrollbackRead {
                text: String::new(),
                start_offset: cursor,
                end_offset: cursor,
                truncated_before: cursor > requested,
            };
        }
        let data = inner.buf.make_contiguous();
        let from = (start - oldest) as usize;
        let until = (stop - oldest) as usize;
        if let Some(lines) = lines {
            start = if lines == 0 {
                stop
            } else {
                start + last_lines_start(&data[from..until], lines as usize) as u64
            };
        }
        let data = &data[(start - oldest) as usize..until];
        // A dropped or misaligned start can land inside a multi-byte sequence.
        let mut lead = 0;
        while lead < data.len() && data[lead] & 0xC0 == 0x80 {
            lead += 1;
        }
        start += lead as u64;
        let text = String::from_utf8_lossy(&data[lead..]).into_owned();
        ScrollbackRead {
            text,
            start_offset: start,
            end_offset: stop,
            truncated_before: start > requested,
        }
    }
}

/// Bytes at the end of a buffer that begin but do not complete a UTF-8
/// sequence; `from_end` yields the last bytes backwards, at most three.
fn incomplete_utf8_tail<'a>(mut from_end: impl Iterator<Item = &'a u8>) -> usize {
    let mut back = 0;
    while back < 3 {
        let Some(byte) = from_end.next() else {
            return 0;
        };
        back += 1;
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let expected = match byte {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => return 0,
        };
        return if back < expected { back } else { 0 };
    }
    0
}

/// Index where the last `lines` lines of `data` begin. A final newline
/// terminates its line rather than starting an empty one.
fn last_lines_start(data: &[u8], lines: usize) -> usize {
    let mut end = data.len();
    if end > 0 && data[end - 1] == b'\n' {
        end -= 1;
    }
    let mut crossed = 0;
    for (index, byte) in data[..end].iter().enumerate().rev() {
        if *byte == b'\n' {
            crossed += 1;
            if crossed == lines {
                return index + 1;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled_ring(capacity: usize, chunks: &[&[u8]]) -> ScrollbackRing {
        let ring = ScrollbackRing::new(capacity);
        for chunk in chunks {
            ring.append(chunk);
        }
        ring
    }

    #[test]
    fn offsets_count_every_byte_and_since_returns_only_new_output() {
        let ring = ScrollbackRing::new(1024);
        assert_eq!(ring.read(None, None).text, "");
        assert_eq!(ring.read(None, None).end_offset, 0);

        ring.append(b"hello\n");
        let first = ring.read(None, None);
        assert_eq!(first.text, "hello\n");
        assert_eq!(first.start_offset, 0);
        assert_eq!(first.end_offset, 6);
        assert!(!first.truncated_before);

        ring.append(b"world\n");
        let next = ring.read(Some(first.end_offset), None);
        assert_eq!(next.text, "world\n");
        assert_eq!(next.start_offset, 6);
        assert_eq!(next.end_offset, 12);
        assert!(!next.truncated_before);

        let idle = ring.read(Some(next.end_offset), None);
        assert_eq!(idle.text, "");
        assert_eq!(idle.start_offset, 12);
        assert_eq!(idle.end_offset, 12);
    }

    #[test]
    fn dropping_the_oldest_bytes_keeps_offsets_consistent() {
        let ring = ScrollbackRing::new(8);
        for line in [b"one\n" as &[u8], b"two\n", b"three\n", b"four\n"] {
            ring.append(line);
        }
        assert_eq!(ring.end_offset(), 19);
        let read = ring.read(None, None);
        assert_eq!(read.text, "ee\nfour\n");
        assert_eq!((read.start_offset, read.end_offset), (11, 19));
        assert!(read.truncated_before);
        let from_cursor = ring.read(Some(0), None);
        assert_eq!(from_cursor.text, read.text);
        assert_eq!(from_cursor.start_offset, read.start_offset);
        assert!(from_cursor.truncated_before);
        let tail = ring.read(Some(15), None);
        assert_eq!(tail.text, "our\n");
        assert_eq!(tail.start_offset, 15);
        assert!(!tail.truncated_before);
    }

    #[test]
    fn lines_returns_the_last_lines_within_the_ring() {
        let ring = filled_ring(1024, &[b"one\ntwo\nthree\nfour"]);
        assert_eq!(ring.read(None, Some(2)).text, "three\nfour");
        assert_eq!(ring.read(None, Some(1)).text, "four");
        assert_eq!(ring.read(None, Some(9)).text, "one\ntwo\nthree\nfour");
        assert_eq!(ring.read(None, Some(0)).text, "");
        let complete = filled_ring(1024, &[b"one\ntwo\nthree\n"]);
        assert_eq!(complete.read(None, Some(2)).text, "two\nthree\n");
        assert_eq!(complete.read(None, Some(1)).text, "three\n");
        let window = filled_ring(1024, &[b"skip\nkeep\nthis\n"]);
        assert_eq!(window.read(Some(5), Some(1)).text, "this\n");
        assert_eq!(window.read(Some(5), Some(1)).start_offset, 10);
    }

    #[test]
    fn multi_byte_sequences_split_at_read_and_ring_boundaries() {
        let ring = ScrollbackRing::new(1024);
        ring.append("héllo ".as_bytes());
        let pending = ring.read(None, None);
        assert_eq!(pending.text, "héllo ");
        assert_eq!(pending.end_offset, 7);

        // "wörld" split inside the two-byte "ö".
        ring.append(b"w\xc3");
        let split = ring.read(Some(pending.end_offset), None);
        assert_eq!(split.text, "w");
        assert_eq!(split.end_offset, 8);
        assert_eq!(ring.end_offset(), 8);
        ring.append(b"\xb6rld\n");
        let rest = ring.read(Some(split.end_offset), None);
        assert_eq!(rest.text, "örld\n");
        assert_eq!(pending.text + "w" + &rest.text, "héllo wörld\n");

        // The ring boundary cuts the two-byte "é" in "aé australe".
        let cut = filled_ring(10, &["aé australe".as_bytes()]);
        let read = cut.read(None, None);
        assert_eq!(read.text, " australe");
        assert_eq!(read.start_offset, 3);
        assert!(read.truncated_before);
        // A read larger than the ring keeps only its tail.
        let huge = ScrollbackRing::new(4);
        huge.append(b"0123456789");
        assert_eq!(huge.read(None, None).text, "6789");
        assert_eq!(huge.read(None, None).start_offset, 6);
    }

    #[test]
    fn a_disabled_ring_keeps_counting() {
        let ring = filled_ring(0, &[b"first\n", b"second\n"]);
        let read = ring.read(None, None);
        assert_eq!(read.text, "");
        assert_eq!(read.end_offset, 13);
        assert!(read.truncated_before);
        let tail = ring.read(Some(13), None);
        assert_eq!(tail.text, "");
        assert_eq!(tail.end_offset, 13);
        assert!(!tail.truncated_before);
    }

    #[test]
    fn a_cursor_beyond_the_end_never_moves_backwards() {
        let ring = filled_ring(16, &[b"abc"]);
        let read = ring.read(Some(100), None);
        assert_eq!(read.text, "");
        assert_eq!(read.start_offset, 100);
        assert_eq!(read.end_offset, 100);
    }

    #[test]
    fn invalid_bytes_decode_lossily_without_losing_the_rest() {
        let ring = filled_ring(16, &[b"a\xffb\n"]);
        assert_eq!(ring.read(None, None).text, "a\u{fffd}b\n");
    }
}
