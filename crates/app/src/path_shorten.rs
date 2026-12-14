//! Compact display of a path: inserts an ellipsis in the middle when the
//! path is too long.
//!
//! Length is counted in CHARS, not bytes. The previous version compared
//! `s.len()` (bytes) but sliced by `chars`, so a path of 60 Chinese
//! characters (180 bytes) was "shortened" into 60 characters again — a no-op —
//! while a 61-character ASCII path was shortened. Mixed-script paths were
//! shortened to an unpredictable length.

use std::path::Path;

/// Maximum number of characters kept in a shortened path.
const MAX_LEN: usize = 60;

pub fn shorten(p: &Path) -> String {
    let s = p.display().to_string();
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= MAX_LEN {
        return s;
    }
    // Insert ellipsis in the middle.
    let head_keep = MAX_LEN / 2 - 1;
    let tail_keep = MAX_LEN - head_keep - 1;
    if chars.len() <= head_keep + tail_keep {
        return s;
    }
    let head: String = chars.iter().take(head_keep).collect();
    let tail: String = chars
        .iter()
        .rev()
        .take(tail_keep)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}…{tail}")
}
