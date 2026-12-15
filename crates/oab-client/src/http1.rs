//! Shared HTTP/1.1 framing helpers for the crate's hand-rolled clients
//! (vending fetch, Discord REST). One implementation of header-end
//! detection and chunked transfer-decoding, so a framing fix lands in
//! exactly one place; each client keeps only its method/status/body
//! layer. Both `\r\n` and bare-`\n` terminators are tolerated.

use anyhow::{bail, Context, Result};

/// Locate the end of the header block: returns `(index, terminator_len)`
/// for the first `\r\n\r\n` or `\n\n`.
pub fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((i, 4));
    }
    raw.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2))
}

/// Locate the end of one line: returns `(index, terminator_len)` for the
/// first `\r\n` or bare `\n`.
pub fn find_line_end(data: &[u8]) -> Option<(usize, usize)> {
    if let Some(i) = data.windows(2).position(|w| w == b"\r\n") {
        return Some((i, 2));
    }
    data.iter().position(|&b| b == b'\n').map(|i| (i, 1))
}

/// Decode a `Transfer-Encoding: chunked` body, refusing more than
/// `max_bytes` of decoded output. `label` names the peer in errors.
pub fn decode_chunked(data: &[u8], max_bytes: usize, label: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let (line_end, term_len) =
            find_line_end(rest).with_context(|| format!("malformed chunked body from {label}"))?;
        let size_str = std::str::from_utf8(&rest[..line_end])
            .context("chunk size is not UTF-8")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid chunk size {size_str:.20}"))?;
        let body_start = line_end + term_len;
        if size == 0 {
            break;
        }
        // A single chunk larger than the cap can never be valid, and the
        // end offset must be computed with checked arithmetic: a hostile
        // size (e.g. 0x7fffffffffffffff) must be an error, never a panic.
        if size > max_bytes {
            bail!("chunked body from {label} exceeds maximum size of {max_bytes} bytes");
        }
        let body_end = body_start
            .checked_add(size)
            .context("chunk size overflows the response buffer")?;
        if rest.len() < body_end {
            bail!("chunked body from {label} is truncated");
        }
        out.extend_from_slice(&rest[body_start..body_end]);
        if out.len() > max_bytes {
            bail!("chunked body from {label} exceeds maximum size of {max_bytes} bytes");
        }
        rest = &rest[body_end..];
        // Skip the trailing CRLF after the chunk data.
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        } else if rest.starts_with(b"\n") {
            rest = &rest[1..];
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_end_tolerates_crlf_and_bare_lf() {
        assert_eq!(find_header_end(b"HTTP/1.1 200 OK\r\n\r\nx"), Some((15, 4)));
        assert_eq!(find_header_end(b"HTTP/1.1 200 OK\n\nx"), Some((15, 2)));
        assert_eq!(find_header_end(b"no terminator"), None);
    }

    #[test]
    fn chunked_round_trip_and_cap() {
        let raw = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw, 1024, "test").unwrap(), b"Wikipedia");
        assert!(decode_chunked(raw, 4, "test").is_err());
        assert!(decode_chunked(b"zz\r\nWiki\r\n", 1024, "test").is_err());
        assert!(decode_chunked(b"9\r\nWiki\r\n", 1024, "test").is_err());
        // Hostile sizes must error, never panic (checked arithmetic).
        assert!(decode_chunked(b"7fffffffffffffff\r\nWiki\r\n", usize::MAX, "test").is_err());
        assert!(decode_chunked(b"ffffffffffffffff\r\nWiki\r\n", 1024, "test").is_err());
    }
}
