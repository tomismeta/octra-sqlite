//! Pure zero-dependency `backup_chunk` progress, bounds, and response validation kernel.
//!
//! Shared directly between `src/cli/portability.rs` and `formal/kani/`.

/// SQLite page size used by Circle VFS (`OSQLVFS4`).
pub const BACKUP_PAGE_BYTES: u64 = 4_096;

/// Expected parameters for one `backup_chunk` RPC request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupChunkExpectation {
    /// Expected active storage generation.
    pub generation: u64,
    /// 1-indexed starting SQLite page.
    pub start_page: u64,
    /// Number of pages requested in this chunk.
    pub chunk_pages: u64,
    /// Total database page count.
    pub page_count: u64,
    /// Total database file size in bytes.
    pub file_bytes: u64,
}

/// Decoded numeric metadata reported by a `backup_chunk` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupChunkObserved {
    /// Whether `chunk.ok == Some(true)`.
    pub ok: bool,
    /// Reported generation.
    pub generation: u64,
    /// Reported 1-indexed starting page.
    pub start_page: u64,
    /// Reported pages included in this chunk.
    pub chunk_pages: u64,
    /// Reported total database pages.
    pub page_count: u64,
    /// Reported total file bytes.
    pub file_bytes: u64,
    /// Decoded byte length of `data_b64`.
    pub decoded_bytes: u64,
}

/// Validation failure for a `backup_chunk` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupChunkError {
    /// Chunk reported `ok != true`.
    NotOk,
    /// Metadata field drifted from the snapshot expectation.
    MetadataMismatch,
    /// Decoded payload length does not match `chunk_pages * BACKUP_PAGE_BYTES`.
    ByteLengthMismatch,
}

/// Compute the number of pages to request for the next chunk starting at 1-indexed `page`.
///
/// Returns `0` when `page > page_count`, `page == 0`, or `max_chunk_pages == 0`.
pub const fn next_backup_chunk_pages(page: u64, page_count: u64, max_chunk_pages: u64) -> u64 {
    if page == 0 || page > page_count || max_chunk_pages == 0 {
        return 0;
    }
    let remaining = (page_count - page) + 1;
    if remaining < max_chunk_pages {
        remaining
    } else {
        max_chunk_pages
    }
}

/// Validate one `backup_chunk` response against its snapshot expectation.
pub const fn validate_backup_chunk(
    expected: BackupChunkExpectation,
    observed: BackupChunkObserved,
) -> Result<(), BackupChunkError> {
    if !observed.ok {
        return Err(BackupChunkError::NotOk);
    }
    if observed.generation != expected.generation
        || observed.start_page != expected.start_page
        || observed.chunk_pages != expected.chunk_pages
        || observed.page_count != expected.page_count
        || observed.file_bytes != expected.file_bytes
    {
        return Err(BackupChunkError::MetadataMismatch);
    }
    let Some(expected_len) = expected.chunk_pages.checked_mul(BACKUP_PAGE_BYTES) else {
        return Err(BackupChunkError::ByteLengthMismatch);
    };
    if observed.decoded_bytes != expected_len {
        return Err(BackupChunkError::ByteLengthMismatch);
    }
    Ok(())
}

/// Advance the running `hashed_bytes` counter by the valid bytes contributed by `chunk_bytes`.
pub const fn advance_hashed_bytes(hashed_bytes: u64, chunk_bytes: u64, file_bytes: u64) -> u64 {
    let remaining = file_bytes.saturating_sub(hashed_bytes);
    let take = if chunk_bytes < remaining {
        chunk_bytes
    } else {
        remaining
    };
    hashed_bytes + take
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_backup_loop_covers_exact_pages_and_hashes_exact_file_bytes() {
        let page_count: u64 = kani::any();
        let max_chunk_pages: u64 = kani::any();
        let tail_slack: u64 = kani::any();
        kani::assume(page_count >= 1 && page_count <= 16);
        kani::assume(max_chunk_pages >= 1 && max_chunk_pages <= 64);
        kani::assume(tail_slack < BACKUP_PAGE_BYTES);
        let file_bytes = page_count * BACKUP_PAGE_BYTES - tail_slack;

        let mut page = 1u64;
        let mut hashed_bytes = 0u64;
        let mut chunks = 0u64;
        while page <= page_count {
            let chunk_pages = next_backup_chunk_pages(page, page_count, max_chunk_pages);
            assert!(chunk_pages >= 1 && chunk_pages <= max_chunk_pages);
            let chunk_bytes = chunk_pages * BACKUP_PAGE_BYTES;
            let expected = BackupChunkExpectation {
                generation: 7,
                start_page: page,
                chunk_pages,
                page_count,
                file_bytes,
            };
            let observed = BackupChunkObserved {
                ok: true,
                generation: 7,
                start_page: page,
                chunk_pages,
                page_count,
                file_bytes,
                decoded_bytes: chunk_bytes,
            };
            assert!(validate_backup_chunk(expected, observed).is_ok());
            hashed_bytes = advance_hashed_bytes(hashed_bytes, chunk_bytes, file_bytes);
            page += chunk_pages;
            chunks += 1;
        }
        assert_eq!(page, page_count + 1);
        assert_eq!(hashed_bytes, file_bytes);
        assert!(chunks >= 1 && chunks <= page_count);
        kani::cover!(chunks == 1);
        kani::cover!(chunks > 1 && tail_slack > 0);
    }

    #[kani::proof]
    fn prove_backup_chunk_validator_rejects_any_drift() {
        let expected = BackupChunkExpectation {
            generation: kani::any(),
            start_page: kani::any(),
            chunk_pages: kani::any(),
            page_count: kani::any(),
            file_bytes: kani::any(),
        };
        kani::assume(expected.chunk_pages >= 1 && expected.chunk_pages <= 64);
        let observed = BackupChunkObserved {
            ok: kani::any(),
            generation: kani::any(),
            start_page: kani::any(),
            chunk_pages: kani::any(),
            page_count: kani::any(),
            file_bytes: kani::any(),
            decoded_bytes: kani::any(),
        };
        let res = validate_backup_chunk(expected, observed);
        if res.is_ok() {
            assert!(observed.ok);
            assert_eq!(observed.generation, expected.generation);
            assert_eq!(observed.start_page, expected.start_page);
            assert_eq!(observed.chunk_pages, expected.chunk_pages);
            assert_eq!(observed.page_count, expected.page_count);
            assert_eq!(observed.file_bytes, expected.file_bytes);
            assert_eq!(
                observed.decoded_bytes,
                expected.chunk_pages * BACKUP_PAGE_BYTES
            );
        }
        kani::cover!(res.is_ok());
        kani::cover!(res == Err(BackupChunkError::NotOk));
        kani::cover!(res == Err(BackupChunkError::MetadataMismatch));
        kani::cover!(res == Err(BackupChunkError::ByteLengthMismatch));
    }
}
