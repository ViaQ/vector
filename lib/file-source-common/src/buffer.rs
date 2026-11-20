use crate::FilePosition;
use std::{cmp::min, io, pin::Pin};

use bstr::Finder;
use bytes::BytesMut;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

#[derive(Debug)]
pub struct DiscardedLine {
    /// The true original size of the oversized line (all bytes before the delimiter).
    pub original_size: usize,
    /// The sample retained for error reporting or truncation (up to `retain_cap` bytes).
    pub sample: BytesMut,
    /// Offset of the line's first byte in the file.
    pub start_position: FilePosition,
    /// Offset one past the line's delimiter, used for file checkpointing.
    /// If the line is still being read, this tracks provisional progress.
    pub end_position: FilePosition,
}

/// Cross-call state for an oversized line whose delimiter hasn't been seen yet.
///
/// `buf` cannot be relied on to carry this across calls: once a line is known to be
/// oversized, `buf` stops growing (so we don't hold the whole line in memory), so its
/// length no longer reflects how many bytes of the line have actually been consumed.
/// Without persisting `accumulated_size`/`start_position` explicitly, a retry would
/// under-count the line (the bytes consumed after `buf` froze but before this retry
/// began are otherwise lost) and mis-derive the line's start offset from `buf.len()`.
#[derive(Debug)]
pub struct PendingOversizedLine {
    start_position: FilePosition,
    accumulated_size: usize,
    sample: BytesMut,
}

pub struct ReadResult {
    pub successfully_read: Option<usize>,
    pub discarded_for_size_and_truncated: Vec<DiscardedLine>,
}

/// Read up to `max_size` bytes from `reader`, splitting by `delim`
///
/// The function reads up to `max_size` bytes from `reader`, splitting the input
/// by `delim`. If a `delim` is not found in `reader` before `max_size` bytes
/// are read then the reader is polled until `delim` is found and the results
/// are discarded. Else, the result is written into `buf`.
///
/// The return is unusual. In the Err case this function has not written into
/// `buf` and the caller should not examine its contents. In the Ok case if the
/// inner value is None the caller should retry the call as the buffering read
/// hit the end of the buffer but did not find a `delim` yet, indicating that
/// we've sheered a write or that there were no bytes available in the `reader`
/// and the `reader` was very sure about it. If the inner value is Some the
/// interior `usize` is the number of bytes written into `buf`.
///
/// Tweak of
/// <https://github.com/rust-lang/rust/blob/bf843eb9c2d48a80a5992a5d60858e27269f9575/src/libstd/io/mod.rs#L1471>.
///
/// # Performance
///
/// Benchmarks indicate that this function processes in the high single-digit
/// GiB/s range for buffers of length 1KiB. For buffers any smaller than this
/// the overhead of setup dominates our benchmarks.
pub async fn read_until_with_max_size<'a, R: AsyncBufRead + ?Sized + Unpin>(
    reader: Pin<Box<&'a mut R>>,
    position: &'a mut FilePosition,
    delim: &'a [u8],
    buf: &'a mut BytesMut,
    max_size: usize,
    retain_cap: usize,
    pending_oversized: &mut Option<PendingOversizedLine>,
) -> io::Result<ReadResult> {
    let mut total_read = 0;
    let delim_finder = Finder::new(delim);
    let delim_len = delim.len();
    let mut discarded_for_size_and_truncated: Vec<DiscardedLine> = Vec::new();
    let mut reader = Box::new(reader);

    // Resume a line already known to be oversized from a previous call, rather than
    // re-deriving its size/start from `buf` (see `PendingOversizedLine`).
    let mut discarding = pending_oversized.is_some();
    let (mut line_bytes, line_start_position, mut sample) = match pending_oversized.take() {
        Some(pending) => (
            pending.accumulated_size,
            pending.start_position,
            Some(pending.sample),
        ),
        None => {
            // Tracks line length (excluding delimiters). Continues counting even after
            // `buf` stops growing when an oversized line is being discarded.
            let line_bytes = buf.len();
            // Start offset of the current line, accounting for any bytes carried over in `buf`.
            let line_start_position = position.saturating_sub(line_bytes as u64);
            (line_bytes, line_start_position, None)
        }
    };
    // Buffers potential multi-byte delimiters that straddle reader chunk boundaries.
    let mut partial_delim: BytesMut = BytesMut::with_capacity(delim_len);

    loop {
        // Read the next chunk of data
        let available: &[u8] = match reader.fill_buf().await {
            Ok(n) => n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };

        // First, check if we have a partial delimiter from the previous iteration/buffer
        if !partial_delim.is_empty() {
            let expected_suffix = &delim[partial_delim.len()..];
            let expected_suffix_len = expected_suffix.len();

            // We already know that we have a partial delimiter match from the previous buffer.
            // Here we check what part of the delimiter is missing and whether the new buffer
            // contains the remaining part.
            if available.len() >= expected_suffix_len
                && &available[..expected_suffix_len] == expected_suffix
            {
                // Complete delimiter found! Consume the remainder of the delimiter so we can start
                // processing data after the delimiter.
                reader.consume(expected_suffix_len);
                *position += expected_suffix_len as u64;
                total_read += expected_suffix_len;
                partial_delim.clear();

                if discarding {
                    discarded_for_size_and_truncated.push(DiscardedLine {
                        original_size: line_bytes,
                        sample: sample.take().unwrap_or_default(),
                        start_position: line_start_position,
                        end_position: *position,
                    });
                    buf.clear();
                    return Ok(ReadResult {
                        successfully_read: None,
                        discarded_for_size_and_truncated,
                    });
                }

                // Found a complete delimiter, return the current buffer so we can proceed with the
                // next record after this delimiter in the next call.
                return Ok(ReadResult {
                    successfully_read: Some(total_read),
                    discarded_for_size_and_truncated,
                });
            } else {
                // Not a complete delimiter after all.
                // Add partial_delim to output buffer as it is actual data.
                if !discarding {
                    buf.extend_from_slice(&partial_delim);
                }
                line_bytes += partial_delim.len();
                partial_delim.clear();
                // Continue processing current available buffer
            }
        }

        let (done, used) = {
            match delim_finder.find(available) {
                Some(i) => {
                    if !discarding {
                        buf.extend_from_slice(&available[..i]);
                    }
                    line_bytes += i;
                    (true, i + delim_len)
                }
                None => {
                    // No delimiter found in current buffer. But there could be a partial delimiter
                    // at the end of this buffer. For multi-byte delimiters like \r\n, we need
                    // to handle the case where the delimiter is split across buffer boundaries
                    // (e.g. \r in the "old" buffer, then we read new data and find \n in the new
                    // buffer).
                    let mut partial_match_len = 0;

                    // We only need to check if we're not already at the end of the buffer and if we
                    // have a delimiter that has more than one byte.
                    if !available.is_empty() && delim_len > 1 {
                        // Check if the end of the current buffer matches a prefix of the delimiter
                        // by testing from longest to shortest possible prefix.
                        //
                        // This loop runs at most (delim_len - 1) iterations:
                        //   - 2-byte delimiter (\r\n): 1 iteration max
                        //   - 5-byte delimiter: 4 iterations max
                        //
                        // This part of the code is only called if all of these are true:
                        //
                        // - We have a new buffer (e.g. every 8kB, i.e. only called once per buffer)
                        // - We have a multi-byte delimiter
                        // - This delimiter could not be found in the current buffer
                        //
                        // Even for longer delimiters the performance impact is negligible.
                        //
                        // Example 1:
                        //   Delimiter: \r\n
                        //   Iteration 1: It checks if the current buffer ends with "\r",
                        //     if it does we have a potential partial delimiter.
                        //   The next chunk will confirm whether this is truly part of a delimiter.

                        // Example 2:
                        //   Delimiter: ABCDE
                        //   Iteration 1: It checks if the current buffer ends with "ABCD" (we don't
                        //     need to check "ABCDE" because that would have been caught by
                        //     `delim_finder.find` earlier)
                        //   Iteration 2: It checks if the current buffer ends with "ABC"
                        //   Iterations 3-4: Same for "AB" and "A"
                        for prefix_len in (1..delim_len).rev() {
                            if available.len() >= prefix_len
                                && available.ends_with(&delim[..prefix_len])
                            {
                                partial_match_len = prefix_len;
                                break;
                            }
                        }
                    }

                    let bytes_to_copy = available.len() - partial_match_len;

                    if !discarding && bytes_to_copy > 0 {
                        buf.extend_from_slice(&available[..bytes_to_copy]);
                    }
                    line_bytes += bytes_to_copy;

                    // If we found a potential partial delimiter, save it for the next iteration
                    if partial_match_len > 0 {
                        partial_delim.clear();
                        partial_delim.extend_from_slice(&available[bytes_to_copy..]);
                    }

                    (false, available.len())
                }
            }
        };

        // Check if we're at EOF before we start processing
        // (for borrow checker, has to come before `consume`)
        let at_eof = available.is_empty();

        reader.consume(used);
        *position += used as u64; // do this at exactly same time
        total_read += used;

        if !discarding && buf.len() > max_size {
            // Keep only up to `retain_cap` bytes so we can emit a usable error message
            // (`Drop`) or a truncated line (`Truncate`) without holding the whole oversized
            // line in memory. But track the true original size for accurate telemetry.
            let length_to_keep = min(retain_cap, buf.len());
            let mut captured: BytesMut = BytesMut::zeroed(length_to_keep);
            captured.copy_from_slice(&buf[0..length_to_keep]);
            sample = Some(captured);
            discarding = true;
        }

        if done {
            if !discarding {
                return Ok(ReadResult {
                    successfully_read: Some(total_read),
                    discarded_for_size_and_truncated,
                });
            } else {
                discarded_for_size_and_truncated.push(DiscardedLine {
                    original_size: line_bytes,
                    sample: sample.take().unwrap_or_default(),
                    start_position: line_start_position,
                    end_position: *position,
                });
                buf.clear();
                return Ok(ReadResult {
                    successfully_read: None,
                    discarded_for_size_and_truncated,
                });
            }
        } else if used == 0 && at_eof {
            if discarding {
                // The delimiter still hasn't shown up. Persist the accumulated size,
                // start position, and sample explicitly rather than relying on `buf`:
                // once discarding, `buf` no longer grows, so on the next call its
                // length would under-represent how much of the line has actually been
                // consumed (losing bytes read between overflow detection and this EOF,
                // and corrupting the start-position/size computed by the next call).
                *pending_oversized = Some(PendingOversizedLine {
                    start_position: line_start_position,
                    accumulated_size: line_bytes,
                    sample: sample.take().unwrap_or_default(),
                });
                // `buf`'s only purpose while discarding was to seed the sample above;
                // it must not be surfaced as a raw line's content by the caller.
                buf.clear();
            }

            // Return None to signal the caller to retry later.
            return Ok(ReadResult {
                successfully_read: None,
                discarded_for_size_and_truncated,
            });
        }
    }
}

#[cfg(test)]
mod test {
    use std::{io::Cursor, num::NonZeroU8, ops::Range};

    use bytes::{BufMut, BytesMut};
    use quickcheck::{QuickCheck, TestResult};
    use tokio::io::BufReader;

    use super::read_until_with_max_size;
    use crate::buffer::{DiscardedLine, PendingOversizedLine};

    /// Drives `read_until_with_max_size` until a valid line or EOF is reached,
    /// collecting any oversized-line records yielded along the way.
    /// Returns `true` if a valid line was produced.
    async fn read_one_line<R: tokio::io::AsyncBufRead + ?Sized + Unpin>(
        reader: &mut R,
        position: &mut u64,
        delim: &[u8],
        buf: &mut BytesMut,
        max_size: usize,
        retain_cap: usize,
        pending_oversized: &mut Option<PendingOversizedLine>,
    ) -> (bool, Vec<DiscardedLine>) {
        let mut discarded = Vec::new();
        loop {
            let result = read_until_with_max_size(
                Box::pin(&mut *reader),
                position,
                delim,
                buf,
                max_size,
                retain_cap,
                pending_oversized,
            )
            .await
            .unwrap();

            let yielded_discard = !result.discarded_for_size_and_truncated.is_empty();
            discarded.extend(result.discarded_for_size_and_truncated);

            if result.successfully_read.is_some() {
                return (true, discarded);
            }
            // No line and nothing discarded means the reader is genuinely stuck at EOF.
            if !yielded_discard {
                return (false, discarded);
            }
        }
    }

    async fn qc_inner(chunks: Vec<Vec<u8>>, delim: u8, max_size: NonZeroU8) -> TestResult {
        // The `global_data` is the view of `chunks` as a single contiguous
        // block of memory. Where `chunks` simulates what happens when bytes are
        // fitfully available `global_data` is the view of all chunks assembled
        // after every byte is available.
        let mut global_data = BytesMut::new();

        // `DelimDetails` describes the nature of each delimiter found in the
        // `chunks`.
        #[derive(Clone)]
        struct DelimDetails {
            /// Index in `global_data`, absolute offset
            global_index: usize,
            /// Index in each `chunk`, relative offset
            interior_index: usize,
            /// Whether this delimiter was within `max_size` of its previous
            /// peer
            within_max_size: bool,
            /// Which chunk in `chunks` this delimiter was found in
            chunk_index: usize,
            /// The range of bytes that this delimiter bounds with its previous
            /// peer
            byte_range: Range<usize>,
        }

        // Move through the `chunks` and discover at what positions an instance
        // of `delim` exists in the chunk stream and whether that `delim` is
        // more than `max_size` bytes away from the previous `delim`. This loop
        // constructs the `facts` vector that holds `DelimDetails` instances and
        // also populates `global_data`.
        let mut facts: Vec<DelimDetails> = Vec::new();
        let mut global_index: usize = 0;
        let mut previous_offset: usize = 0;
        for (i, chunk) in chunks.iter().enumerate() {
            for (interior_index, byte) in chunk.iter().enumerate() {
                global_data.put_u8(*byte);
                if *byte == delim {
                    let span = global_index - previous_offset;
                    let within_max_size = span <= max_size.get() as usize;
                    facts.push(DelimDetails {
                        global_index,
                        within_max_size,
                        chunk_index: i,
                        interior_index,
                        byte_range: (previous_offset..global_index),
                    });
                    previous_offset = global_index + 1;
                }
                global_index += 1;
            }
        }

        // Our model is only concerned with the first valid delimiter in the
        // chunk stream. As such, discover that first valid delimiter and record
        // it specially.
        let mut first_delim: Option<DelimDetails> = None;
        for fact in &facts {
            if fact.within_max_size {
                first_delim = Some(fact.clone());
                break;
            }
        }

        let mut position = 0;
        let mut buffer = BytesMut::with_capacity(max_size.get() as usize);
        // Must persist across chunks, just like `position` and `buffer`: an oversized
        // line can span more than one chunk before its delimiter (or EOF) is seen.
        let mut pending_oversized: Option<PendingOversizedLine> = None;
        // NOTE: The delimiter may be multiple bytes wide but for the purpose of
        // this model a single byte does well enough.
        let delimiter: [u8; 1] = [delim];
        for (idx, chunk) in chunks.iter().enumerate() {
            let mut reader = BufReader::new(Cursor::new(&chunk));

            let position_before = position;
            let (read_line, _discarded) = read_one_line(
                &mut reader,
                &mut position,
                &delimiter,
                &mut buffer,
                max_size.get() as usize,
                max_size.get() as usize,
                &mut pending_oversized,
            )
            .await;
            let consumed = (position - position_before) as usize;

            if !read_line {
                // Subject only fails to produce a line if this is the last chunk _and_
                // the chunk did not contain a delimiter _or_ the delimiter
                // was outside the max_size range _or_ the current chunk is empty.
                let has_valid_delimiter = facts
                    .iter()
                    .any(|details| (details.chunk_index == idx) && details.within_max_size);
                assert!(chunk.is_empty() || !has_valid_delimiter)
            } else {
                // Now that the function has returned we confirm that the
                // returned details match our `first_delim` and also that
                // the `buffer` is populated correctly.
                assert!(first_delim.is_some());
                assert_eq!(
                    first_delim.clone().unwrap().global_index + 1,
                    position as usize
                );
                assert_eq!(first_delim.clone().unwrap().interior_index + 1, consumed);
                assert_eq!(
                    buffer.get(..),
                    global_data.get(first_delim.unwrap().byte_range)
                );
                break;
            }
        }

        TestResult::passed()
    }

    #[tokio::test]
    async fn qc_read_until_with_max_size() {
        // The `read_until_with_max` function is intended to be called
        // multiple times until it returns Ok(Some(usize)). The function
        // should never return error in this test. If the return is None we
        // will call until it is not. Once return is Some the interior value
        // should be the position of the first delim in the buffer, unless
        // that delim is past the max_size barrier in which case it will be
        // the position of the first delim that is within some multiple of
        // max_size.
        //
        // I think I will adjust the function to have a richer return
        // type. This will help in the transition to async.
        fn inner(chunks: Vec<Vec<u8>>, delim: u8, max_size: NonZeroU8) -> TestResult {
            let handle = tokio::runtime::Handle::current();
            handle.block_on(qc_inner(chunks, delim, max_size));
            TestResult::passed()
        }

        tokio::task::spawn_blocking(|| {
            QuickCheck::new()
                .tests(1_000)
                .max_tests(2_000)
                .quickcheck(inner as fn(Vec<Vec<u8>>, u8, NonZeroU8) -> TestResult);
        })
        .await
        .unwrap()
    }

    /// Generic test helper that tests delimiter splits across buffer boundaries
    /// for any delimiter length. This function:
    /// 1. Creates test data with delimiters positioned to split at buffer boundaries
    /// 2. Tests multiple iterations to ensure state tracking works correctly
    /// 3. Verifies all lines are correctly separated without merging
    async fn test_delimiter_boundary_split_helper(delimiter: &[u8], num_lines: usize) {
        let delimiter_len = delimiter.len();

        // Use a buffer capacity that will force splits
        // We'll position delimiters to split at this boundary
        let buffer_capacity = 10;

        // Build test data where each delimiter is positioned to split across buffer boundary
        // Strategy: For each line, calculate position so delimiter starts at boundary - (delimiter_len - 1)
        let mut data = Vec::new();
        let mut expected_lines = Vec::new();

        for i in 0..num_lines {
            // Create line content that positions the delimiter to split at buffer boundary
            // We want the delimiter to straddle a buffer_capacity boundary

            // Calculate how many bytes until the next buffer boundary
            let current_pos = data.len();
            let bytes_until_boundary = buffer_capacity - (current_pos % buffer_capacity);

            // Create line content that will position delimiter to split
            // We want (delimiter_len - 1) bytes before boundary, then 1 byte after
            let line_content = if bytes_until_boundary > delimiter_len {
                let content_len = bytes_until_boundary - (delimiter_len - 1);
                format!("line{:0width$}", i, width = content_len.saturating_sub(4)).into_bytes()
            } else {
                // Not enough room in this buffer, pad to next boundary
                let padding = bytes_until_boundary;
                let extra_content = buffer_capacity - (delimiter_len - 1);
                let mut content = vec![b'X'; padding];
                content.extend_from_slice(
                    format!("L{:0width$}", i, width = extra_content.saturating_sub(1)).as_bytes(),
                );
                content
            };

            expected_lines.push(line_content.clone());
            data.extend_from_slice(&line_content);
            data.extend_from_slice(delimiter);
        }

        // Now test reading this data
        let cursor = Cursor::new(data);
        let mut reader = BufReader::with_capacity(buffer_capacity, cursor);
        let mut position = 0;
        let max_size = 1024;

        // Read each line and verify it matches expected
        for (i, expected_line) in expected_lines.iter().enumerate() {
            let mut buffer = BytesMut::new();
            let mut pending_oversized: Option<PendingOversizedLine> = None;
            let result = read_until_with_max_size(
                Box::pin(&mut reader),
                &mut position,
                delimiter,
                &mut buffer,
                max_size,
                max_size,
                &mut pending_oversized,
            )
            .await
            .unwrap();

            assert_eq!(
                buffer.as_ref(),
                expected_line.as_slice(),
                "Line {} should match expected content. Got: {:?}, Expected: {:?}",
                i,
                String::from_utf8_lossy(&buffer),
                String::from_utf8_lossy(expected_line)
            );

            assert!(
                result.successfully_read.is_some(),
                "Should find delimiter for line {}",
                i
            );
        }
    }

    #[tokio::test]
    async fn test_single_byte_delimiter_boundary() {
        // Test single-byte delimiter (should work without any special handling)
        test_delimiter_boundary_split_helper(b"\n", 5).await;
    }

    #[tokio::test]
    async fn test_two_byte_delimiter_boundary() {
        // Test two-byte delimiter (CRLF case)
        test_delimiter_boundary_split_helper(b"\r\n", 5).await;
    }

    #[tokio::test]
    async fn test_three_byte_delimiter_boundary() {
        test_delimiter_boundary_split_helper(b"|||", 5).await;
    }

    #[tokio::test]
    async fn test_four_byte_delimiter_boundary() {
        test_delimiter_boundary_split_helper(b"<|>|", 5).await;
    }

    #[tokio::test]
    async fn test_five_byte_delimiter_boundary() {
        test_delimiter_boundary_split_helper(b"<<>>>", 5).await;
    }

    #[tokio::test]
    async fn retain_cap_controls_how_much_of_an_oversized_line_is_kept() {
        // Regression test: the retained sample for an oversized line must be
        // governed by the caller-supplied `retain_cap`, not a hardcoded
        // constant. This is what lets `max_line_bytes_action = "truncate"`
        // retain up to `max_line_bytes`, instead of being capped far below it.
        let max_size = 10;
        let retain_cap = 25;
        let line: &[u8] = b"this line is definitely too long";
        // A trailing short line ensures the call has something valid to
        // return after resolving the oversized line's discard.
        let mut data = Vec::new();
        data.extend_from_slice(line);
        data.extend_from_slice(b"\nok\n");

        let cursor = Cursor::new(data);
        let mut reader = BufReader::new(cursor);
        let mut position: u64 = 0;
        let mut buf = BytesMut::new();
        let mut pending_oversized: Option<PendingOversizedLine> = None;

        let (read_line, discarded) = read_one_line(
            &mut reader,
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await;

        assert!(read_line);
        assert_eq!(buf.as_ref(), b"ok");
        assert_eq!(discarded.len(), 1);
        let discarded = &discarded[0];
        assert_eq!(discarded.original_size, line.len());
        assert_eq!(discarded.sample.len(), retain_cap);
        assert_eq!(&discarded.sample[..], &line[..retain_cap]);
        // The oversized line occupies [0, line.len()) and its delimiter one byte
        // more, so reading resumes at line.len() + 1.
        assert_eq!(discarded.start_position, 0);
        assert_eq!(discarded.end_position, line.len() as u64 + 1);
        assert_eq!(position, line.len() as u64 + 4);
    }

    #[tokio::test]
    async fn each_oversized_line_is_returned_on_its_own() {
        // Regression test: records must not accumulate until a valid line or EOF ends the
        // call. Each retains up to `retain_cap` bytes, so a long run of oversized lines
        // would otherwise hold all of them in memory at once.
        let max_size = 4;
        let retain_cap = 4;
        let data = b"first oversized\nsecond oversized\nok\n";

        let cursor = Cursor::new(data.to_vec());
        let mut reader = BufReader::new(cursor);
        let mut position: u64 = 0;
        let mut buf = BytesMut::new();
        let mut pending_oversized: Option<PendingOversizedLine> = None;

        // Call 1 resolves the first oversized line and nothing else.
        let first = read_until_with_max_size(
            Box::pin(&mut reader),
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await
        .unwrap();
        assert!(first.successfully_read.is_none());
        assert_eq!(first.discarded_for_size_and_truncated.len(), 1);
        assert_eq!(position, 16);

        // Call 2 resolves the second, still without a valid line.
        let second = read_until_with_max_size(
            Box::pin(&mut reader),
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await
        .unwrap();
        assert!(second.successfully_read.is_none());
        assert_eq!(second.discarded_for_size_and_truncated.len(), 1);
        assert_eq!(position, 33);

        // Call 3 produces the valid line, carrying no records.
        let third = read_until_with_max_size(
            Box::pin(&mut reader),
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await
        .unwrap();
        assert!(third.successfully_read.is_some());
        assert!(third.discarded_for_size_and_truncated.is_empty());
        assert_eq!(buf.as_ref(), b"ok");
        assert_eq!(position, data.len() as u64);
    }

    #[tokio::test]
    async fn oversized_line_completes_correctly_after_a_mid_call_fake_eof_retry() {
        // Regression test: bytes consumed *within a single call*, after overflow was
        // first detected but before that call ran out of currently-available data (a
        // "fake EOF" -- the writer just hasn't produced the delimiter yet), used to be
        // silently lost. `buf` freezes at the first-detected prefix once `discarding`
        // flips on, so a retry that re-derives size/start from `buf.len()` would
        // undercount the line and mis-derive its start offset. `PendingOversizedLine`
        // must carry the accurate `accumulated_size`/`start_position` across the retry
        // explicitly instead.
        let max_size = 4;
        let retain_cap = 4;

        // First poll: 12 bytes of the line arrive, no delimiter yet. With a 4-byte
        // reader buffer, `fill_buf` is driven three times within this one call:
        //   1. "AAAA" -> buf grows to 4 bytes (not yet > max_size)
        //   2. "BBBB" -> buf grows to 8 bytes (> max_size: overflow detected HERE;
        //      buf freezes at this 8-byte prefix and `discarding` flips on)
        //   3. "CCCC" -> consumed and counted, but NOT appended to the frozen `buf`
        //   4. empty  -> fake EOF; must persist accumulated_size = 12, not buf.len() = 8
        let chunk1 = b"AAAABBBBCCCC";
        let mut position: u64 = 0;
        let mut buf = BytesMut::new();
        let mut pending_oversized: Option<PendingOversizedLine> = None;

        let mut reader1 = BufReader::with_capacity(4, Cursor::new(chunk1.to_vec()));
        let first = read_until_with_max_size(
            Box::pin(&mut reader1),
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await
        .unwrap();
        assert!(first.successfully_read.is_none());
        assert!(
            first.discarded_for_size_and_truncated.is_empty(),
            "no record should be emitted until the line actually completes"
        );
        assert_eq!(position, chunk1.len() as u64);
        assert!(
            buf.is_empty(),
            "buf must not surface the oversized prefix as a raw line"
        );

        // Second poll: the writer finishes the line.
        let chunk2 = b"DD\n";
        let mut reader2 = BufReader::with_capacity(4, Cursor::new(chunk2.to_vec()));
        let second = read_until_with_max_size(
            Box::pin(&mut reader2),
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await
        .unwrap();

        assert!(second.successfully_read.is_none());
        assert_eq!(second.discarded_for_size_and_truncated.len(), 1);
        let discarded = &second.discarded_for_size_and_truncated[0];
        // The full line is "AAAABBBBCCCCDD" = 14 bytes; none of it may be lost from the count.
        assert_eq!(discarded.original_size, 14);
        assert_eq!(discarded.start_position, 0);
        assert_eq!(discarded.end_position, (chunk1.len() + chunk2.len()) as u64);
        // The sample is the prefix captured when overflow was first detected in call 1.
        assert_eq!(&discarded.sample[..], b"AAAA");
        assert!(pending_oversized.is_none());
    }

    #[tokio::test]
    async fn original_size_counts_a_line_spanning_multiple_reader_buffers() {
        // Regression test: an oversized line longer than the reader's buffer
        // capacity reaches `read_until_with_max_size` across several `fill_buf`
        // chunks. Once the overflow is detected we stop appending to `buf`, so
        // `buf.len()` is no longer a measure of the line. `original_size` must
        // still report every byte of the line up to (but excluding) the
        // delimiter, because it drives both the truncation telemetry and the
        // `start_offset` calculation in `FileServer::run`.
        let max_size = 10;
        let retain_cap = 12;
        let line: &[u8] = b"this line is definitely too long to fit in one chunk";
        let mut data = Vec::new();
        data.extend_from_slice(line);
        data.extend_from_slice(b"\nok\n");

        let cursor = Cursor::new(data);
        // A capacity far below the line length forces multiple reader buffers.
        let mut reader = BufReader::with_capacity(8, cursor);
        let mut position: u64 = 0;
        let mut buf = BytesMut::new();
        let mut pending_oversized: Option<PendingOversizedLine> = None;

        let (read_line, discarded) = read_one_line(
            &mut reader,
            &mut position,
            b"\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await;

        assert!(read_line);
        assert_eq!(buf.as_ref(), b"ok");
        assert_eq!(discarded.len(), 1);
        let discarded = &discarded[0];
        assert_eq!(
            discarded.original_size,
            line.len(),
            "original_size must cover the whole line, not just the bytes \
             buffered when the overflow was first detected"
        );
        // Truncation behavior is unchanged: the sample is still capped at
        // `retain_cap` and holds the head of the line.
        assert_eq!(discarded.sample.len(), retain_cap);
        assert_eq!(&discarded.sample[..], &line[..retain_cap]);
    }

    #[tokio::test]
    async fn original_size_excludes_a_multi_byte_delimiter_split_across_buffers() {
        // The delimiter is split across reader buffers, so its trailing bytes
        // are resolved on the following iteration. Those bytes are delimiter,
        // not line content, and must not inflate `original_size`.
        let max_size = 4;
        let retain_cap = 6;
        // 15 content bytes, then "\r\n" straddling the 8-byte buffer boundary
        // at offset 16.
        let line: &[u8] = b"oversized line\r";
        let mut data = Vec::new();
        data.extend_from_slice(line);
        data.extend_from_slice(b"\r\nok\r\n");
        // `line` deliberately ends in '\r' so a partial delimiter match is
        // carried across a boundary and then turns out to be plain data.
        let expected_len = line.len();

        let cursor = Cursor::new(data);
        let mut reader = BufReader::with_capacity(8, cursor);
        let mut position: u64 = 0;
        let mut buf = BytesMut::new();
        let mut pending_oversized: Option<PendingOversizedLine> = None;

        let (read_line, discarded) = read_one_line(
            &mut reader,
            &mut position,
            b"\r\n",
            &mut buf,
            max_size,
            retain_cap,
            &mut pending_oversized,
        )
        .await;

        assert!(read_line);
        assert_eq!(buf.as_ref(), b"ok");
        assert_eq!(discarded.len(), 1);
        let discarded = &discarded[0];
        assert_eq!(discarded.original_size, expected_len);
        // The delimiter straddles a buffer boundary, so its second byte is consumed on a
        // later iteration than the rest of the line. The end position has to account for
        // it: content is [0, 15), delimiter is [15, 17), so reading resumes at 17.
        assert_eq!(discarded.start_position, 0);
        assert_eq!(discarded.end_position, expected_len as u64 + 2);
    }
}
