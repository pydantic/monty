//! Substring searches for byte slices, including UTF-8 string membership.
//!
//! A scan runs within a single bytecode instruction, so it checks the deadline between chunks.

use memchr::memmem::{Finder, FinderRev};
use monty_types::{ResourceError, ResourceTracker};

use super::SCAN_CHUNK;

/// UTF-8 strings and bytes have identical substring boundaries for a valid UTF-8 needle in a UTF-8 haystack.
pub(in crate::types) fn contains_subsequence(
    haystack: &[u8],
    needle: &[u8],
    tracker: &ResourceTracker,
) -> Result<bool, ResourceError> {
    Ok(needle.is_empty() || find_subsequence(haystack, needle, tracker)?.is_some())
}

/// Finds the first occurrence of `needle` in `haystack`.
///
/// Callers must handle the empty needle: it would spin [`count_non_overlapping`].
/// Repeated scans for the same needle should build one [`Finder`] via
/// [`finder_for`] and call [`find_with`] instead — see their docstrings.
pub(super) fn find_subsequence(
    haystack: &[u8],
    needle: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    match finder_for(needle, haystack) {
        Some(finder) => find_with(&finder, haystack, tracker),
        None => Ok(None),
    }
}

/// Builds a forward finder, or `None` when `needle` cannot fit in `haystack`.
///
/// [`Finder::new`] runs Two-Way preprocessing over the whole needle *before*
/// [`find_with`] reaches its first `check_time()`, so a host-supplied needle
/// longer than the haystack would burn unpolled time on a search that provably
/// cannot match. Every finder must be built through this or [`rfinder_for`].
pub(super) fn finder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<Finder<'n>> {
    (needle.len() <= haystack.len()).then(|| Finder::new(needle))
}

/// Builds a reverse finder, or `None` when `needle` cannot fit in `haystack`.
///
/// The mirror of [`finder_for`], with the same preprocessing rationale.
pub(super) fn rfinder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<FinderRev<'n>> {
    (needle.len() <= haystack.len()).then(|| FinderRev::new(needle))
}

/// Finds the first occurrence of `finder`'s needle in `haystack`.
///
/// Chunks overlap by `needle.len() - 1` so boundary-straddling matches are
/// found; the stride never drops below the needle length so that overlap cannot
/// dominate. Above that floor a chunk spans up to `2 * needle.len()`, so a long
/// needle widens the time-limit overshoot — a window shorter than the
/// needle cannot hold a match.
///
/// Takes the [`Finder`] by reference because constructing one runs Two-Way
/// preprocessing over the needle; callers scanning in a loop (counting,
/// splitting, replacing) build it once rather than per match.
pub(super) fn find_with(
    finder: &Finder<'_>,
    haystack: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    let needle_len = finder.needle().len();
    debug_assert!(needle_len > 0, "callers must handle the empty needle");
    let stride = SCAN_CHUNK.max(needle_len);
    let mut start = 0;
    while start < haystack.len() {
        tracker.check_time()?;
        let end = start
            .saturating_add(stride + needle_len.saturating_sub(1))
            .min(haystack.len());
        if let Some(pos) = finder.find(&haystack[start..end]) {
            return Ok(Some(start + pos));
        }
        start += stride;
    }
    Ok(None)
}

/// Finds the last occurrence of `needle` in `haystack`.
///
/// The mirror of [`find_subsequence`]; [`rfind_with`] is the reusable form.
pub(super) fn rfind_subsequence(
    haystack: &[u8],
    needle: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    match rfinder_for(needle, haystack) {
        Some(finder) => rfind_with(&finder, haystack, tracker),
        None => Ok(None),
    }
}

/// Finds the last occurrence of `finder`'s needle in `haystack`.
///
/// The mirror of [`find_with`], walking chunks from the end; the same
/// preprocessing-reuse rationale applies.
pub(super) fn rfind_with(
    finder: &FinderRev<'_>,
    haystack: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    let needle_len = finder.needle().len();
    debug_assert!(needle_len > 0, "callers must handle the empty needle");
    let stride = SCAN_CHUNK.max(needle_len);
    let mut end = haystack.len();
    while end > 0 {
        tracker.check_time()?;
        let start = end.saturating_sub(stride + needle_len.saturating_sub(1));
        if let Some(pos) = finder.rfind(&haystack[start..end]) {
            return Ok(Some(start + pos));
        }
        end = end.saturating_sub(stride);
    }
    Ok(None)
}

/// Counts non-overlapping occurrences of `needle` in `haystack`.
pub(super) fn count_non_overlapping(
    haystack: &[u8],
    needle: &[u8],
    tracker: &ResourceTracker,
) -> Result<usize, ResourceError> {
    // A single byte can't straddle chunks. Counting each chunk in one pass avoids
    // restarting the search at every match, especially when the byte is frequent.
    if let [byte] = needle {
        let mut count = 0;
        for chunk in haystack.chunks(SCAN_CHUNK) {
            tracker.check_time()?;
            count += bytecount::count(chunk, *byte);
        }
        return Ok(count);
    }
    let Some(finder) = finder_for(needle, haystack) else {
        return Ok(0);
    };
    let mut count = 0;
    let mut pos = 0;
    while let Some(found) = find_with(&finder, &haystack[pos..], tracker)? {
        count += 1;
        pos += found + needle.len();
    }
    Ok(count)
}
