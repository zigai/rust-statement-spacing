use std::path::Path;

use rust_statement_spacing_core::ByteRange;
use rust_statement_spacing_core::text::SourceText;
use rustc_hir::HirId;
use rustc_span::{BytePos, Span};
use sha2::{Digest, Sha256};

pub struct DiagnosticAnchor {
    pub hir_id: HirId,
    pub span: Span,
}

pub fn source_span(anchor: Span, start: BytePos, range: ByteRange) -> Option<Span> {
    let lo = u32::try_from(range.start).ok()?.checked_add(start.0)?;
    let hi = u32::try_from(range.end).ok()?.checked_add(start.0)?;
    Some(anchor.with_lo(BytePos(lo)).with_hi(BytePos(hi)))
}

pub struct SourceFormat {
    pub raw_sha256: String,
    raw_len: usize,
    // Only BOM or CRLF files need an offset table; LF-only offsets are identical.
    text: Option<SourceText>,
}

impl SourceFormat {
    pub fn original_newlines(&self, replacement: String) -> String {
        match &self.text {
            Some(text) => text.original_newlines(&replacement),
            None => replacement,
        }
    }

    pub fn raw_offset(&self, normalized: usize) -> Option<usize> {
        match &self.text {
            Some(text) => text.raw_offset(normalized),
            None => (normalized <= self.raw_len).then_some(normalized),
        }
    }
}

pub fn read_source(path: &Path, compiler_source: &str) -> Result<SourceFormat, String> {
    let raw = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let raw_sha256 = format!("{:x}", Sha256::digest(raw.as_bytes()));
    let unprefixed = raw.strip_prefix('\u{feff}');
    let has_bom = unprefixed.is_some();
    let mut remaining = compiler_source;
    let mut saw_crlf = false;
    let mut saw_lf = false;
    let mismatch = || "on-disk source differs from rustc's source snapshot".to_owned();
    for line in unprefixed.unwrap_or(&raw).split_inclusive('\n') {
        if let Some(line) = line.strip_suffix("\r\n") {
            saw_crlf = true;
            remaining = remaining
                .strip_prefix(line)
                .and_then(|rest| rest.strip_prefix('\n'))
                .ok_or_else(mismatch)?;
        } else {
            saw_lf |= line.ends_with('\n');
            remaining = remaining.strip_prefix(line).ok_or_else(mismatch)?;
        }
    }
    if !remaining.is_empty() {
        return Err(mismatch());
    }
    if saw_crlf && saw_lf {
        return Err("mixed newline styles: run the project's formatter first".into());
    }
    Ok(SourceFormat {
        raw_sha256,
        raw_len: raw.len(),
        text: (has_bom || saw_crlf).then(|| SourceText::new(raw)),
    })
}
