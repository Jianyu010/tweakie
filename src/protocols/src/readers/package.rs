//! Bounded read-only ZIP access for the Office Open XML document family (issue #233).
//!
//! DOCX, XLSX and PPTX are ZIP packages. This module reads the central directory, then inflates
//! only the parts a reader names, never extracting anything to disk and never trusting a size
//! the package declares for more than a cap. It exists instead of a general unzip dependency so
//! the reader controls every bound: the package file, the entry count, one part's decompressed
//! size and the total decompressed bytes per read. Encrypted entries and compression methods
//! other than stored/deflate are refused rather than guessed at.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};
use flate2::read::DeflateDecoder;

/// The largest package file the document reader opens. A larger file is a locator plus an issue.
pub(crate) const MAX_PACKAGE_BYTES: u64 = 64 * 1024 * 1024;

/// The largest decompressed size accepted for one part (one XML document).
pub(crate) const MAX_PART_BYTES: usize = 16 * 1024 * 1024;

/// The most central-directory entries a package may declare.
pub(crate) const MAX_PACKAGE_PARTS: usize = 10_000;

/// The most decompressed bytes one read may take from all parts together.
pub(crate) const MAX_DECOMPRESSED_BYTES: usize = 48 * 1024 * 1024;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const ZIP64_EOCD_SIGNATURE: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const DIGITAL_SIGNATURE: u32 = 0x0505_4b50;

/// An end-of-central-directory record is 22 bytes plus a comment of at most 65 535 bytes.
const MAX_EOCD_SEARCH: usize = 22 + u16::MAX as usize;

/// The most work units spent resolving signature candidates: one per central-directory header,
/// plus one per byte of a trailer examined. Signature bytes in a comment are unlimited, so the
/// candidate count itself is not capped; all candidates are resolved in one ascending sweep over
/// their directory chains, so records forged into a comment — including records naming suffixes
/// of the real directory — cost the bytes walked once, not candidates times bytes.
const MAX_EOCD_WALK_STEPS: usize = 4_000_000;

/// One central-directory entry. Sizes are the declared values; `read` still caps the bytes it
/// actually produces.
#[derive(Debug)]
struct Entry {
    name: String,
    method: u16,
    flags: u16,
    compressed: usize,
    uncompressed: usize,
    offset: usize,
}

/// A parsed ZIP package over borrowed bytes.
#[derive(Debug)]
pub(crate) struct Package<'a> {
    bytes: &'a [u8],
    entries: Vec<Entry>,
}

impl<'a> Package<'a> {
    /// Parse the central directory. A file that is not ZIP, or whose directory is inconsistent,
    /// is a `Failed` issue; a shape the reader refuses on purpose (multi-disk, ZIP64 entry
    /// sizes, too many entries) is `Unsupported`.
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self, Issue> {
        let eocd = find_eocd(bytes)?;
        let comment_len = usize::from(read_u16(bytes, eocd + 20).unwrap_or(0));
        if eocd
            .checked_add(22)
            .and_then(|end| end.checked_add(comment_len))
            .is_none_or(|end| end > bytes.len())
        {
            return Err(failed("the ZIP end-of-directory record is truncated"));
        }
        let disk = read_u16(bytes, eocd + 4).unwrap_or(0);
        let directory_disk = read_u16(bytes, eocd + 6).unwrap_or(0);
        let disk_entries = read_u16(bytes, eocd + 8).unwrap_or(0);
        let entries = read_u16(bytes, eocd + 10).unwrap_or(0);
        let directory_size = read_u32(bytes, eocd + 12).unwrap_or(0);
        let directory_offset = read_u32(bytes, eocd + 16).unwrap_or(0);
        if disk != 0 || directory_disk != 0 || disk_entries != entries {
            return Err(unsupported(
                "the document spans more than one ZIP disk; it was not parsed",
            ));
        }
        let (entries, directory_size, directory_offset) =
            if entries == u16::MAX || directory_size == u32::MAX || directory_offset == u32::MAX {
                zip64_directory(bytes, eocd)?
            } else {
                let size = usize::try_from(directory_size)
                    .map_err(|_| failed("the ZIP directory size does not fit this platform"))?;
                let offset = usize::try_from(directory_offset)
                    .map_err(|_| failed("the ZIP directory offset does not fit this platform"))?;
                (usize::from(entries), size, offset)
            };
        if entries > MAX_PACKAGE_PARTS {
            return Err(unsupported(format!(
                "the document declares {entries} package parts; more than {MAX_PACKAGE_PARTS} \
                 is refused"
            )));
        }
        let directory_end = directory_offset
            .checked_add(directory_size)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| failed("the ZIP central directory lies outside the file"))?;
        let mut cursor = directory_offset;
        let mut parsed = Vec::with_capacity(entries.min(256));
        for _ in 0..entries {
            if cursor.checked_add(46).is_none_or(|end| end > directory_end)
                || read_u32(bytes, cursor) != Some(CENTRAL_SIGNATURE)
            {
                return Err(failed("the ZIP central directory is malformed"));
            }
            let flags = read_u16(bytes, cursor + 8).unwrap_or(0);
            let method = read_u16(bytes, cursor + 10).unwrap_or(0);
            let compressed = read_u32(bytes, cursor + 20).unwrap_or(0);
            let uncompressed = read_u32(bytes, cursor + 24).unwrap_or(0);
            let name_len = usize::from(read_u16(bytes, cursor + 28).unwrap_or(0));
            let extra_len = usize::from(read_u16(bytes, cursor + 30).unwrap_or(0));
            let comment_len = usize::from(read_u16(bytes, cursor + 32).unwrap_or(0));
            let offset = read_u32(bytes, cursor + 42).unwrap_or(0);
            if compressed == u32::MAX || uncompressed == u32::MAX || offset == u32::MAX {
                return Err(unsupported(
                    "a ZIP64 package entry is larger than 4 GiB; it was not parsed",
                ));
            }
            let name_at = cursor + 46;
            let raw_name = bytes
                .get(name_at..name_at + name_len)
                .ok_or_else(|| failed("a ZIP entry name is truncated"))?;
            if raw_name.is_empty() {
                return Err(failed("a ZIP entry has an empty name"));
            }
            // OOXML part names are ASCII/UTF-8; a lossy conversion would expand each invalid
            // byte to three and let crafted names allocate more than the package cap. A name in
            // a legacy code page belongs to an entry the reader never asks for, so it is skipped
            // rather than failing the whole package.
            let name = std::str::from_utf8(raw_name).ok().map(str::to_owned);
            cursor = name_at
                .checked_add(name_len)
                .and_then(|at| at.checked_add(extra_len))
                .and_then(|at| at.checked_add(comment_len))
                .filter(|end| *end <= directory_end)
                .ok_or_else(|| failed("the ZIP central directory is truncated"))?;
            let Some(name) = name else {
                continue;
            };
            parsed.push(Entry {
                name,
                method,
                flags,
                compressed: usize::try_from(compressed)
                    .map_err(|_| failed("a ZIP entry size does not fit this platform"))?,
                uncompressed: usize::try_from(uncompressed)
                    .map_err(|_| failed("a ZIP entry size does not fit this platform"))?,
                offset: usize::try_from(offset)
                    .map_err(|_| failed("a ZIP entry offset does not fit this platform"))?,
            });
        }
        Ok(Self {
            bytes,
            entries: parsed,
        })
    }

    /// Whether the package contains a part with exactly this name. Duplicate names follow the
    /// ZIP convention: later entries shadow earlier ones.
    pub(crate) fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|entry| entry.name == name)
    }

    /// Every entry name in central-directory order, including duplicates.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.name.as_str())
    }

    /// Read one part entirely into memory, bounded by [`MAX_PART_BYTES`] and `budget`, which is
    /// the remaining total decompressed-byte allowance for this read. `Ok(None)` means the
    /// package has no such part.
    pub(crate) fn read(
        &self,
        name: &str,
        deadline: Option<Instant>,
        cancel: &Cancel,
        budget: &mut usize,
    ) -> Result<Option<Vec<u8>>, Issue> {
        let Some(entry) = self.entries.iter().rev().find(|entry| entry.name == name) else {
            return Ok(None);
        };
        if entry.flags & 0x0001 != 0 {
            return Err(unsupported(format!(
                "the package part {name:?} is encrypted; it was not read"
            )));
        }
        if !matches!(entry.method, 0 | 8) {
            return Err(unsupported(format!(
                "the package part {name:?} uses ZIP compression method {}; only stored and \
                 deflate are read",
                entry.method
            )));
        }
        if entry.uncompressed > MAX_PART_BYTES {
            return Err(unsupported(format!(
                "the package part {name:?} would decompress beyond {} MiB; it was not read",
                MAX_PART_BYTES / (1024 * 1024)
            )));
        }
        if entry.uncompressed > *budget {
            return Err(unsupported(
                "the document exceeds the total decompressed-size budget; it was not fully read",
            ));
        }
        if out_of_time(deadline) {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the document reader reached its deadline before reading every part",
            ));
        }
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "the read was cancelled"));
        }
        let local = entry
            .offset
            .checked_add(30)
            .filter(|at| *at <= self.bytes.len())
            .ok_or_else(|| failed("a ZIP local header lies outside the file"))?;
        if read_u32(self.bytes, entry.offset) != Some(LOCAL_SIGNATURE) {
            return Err(failed("a ZIP local header is missing"));
        }
        let local_name_len = usize::from(read_u16(self.bytes, entry.offset + 26).unwrap_or(0));
        let local_extra_len = usize::from(read_u16(self.bytes, entry.offset + 28).unwrap_or(0));
        let name_end = local
            .checked_add(local_name_len)
            .ok_or_else(|| failed("a ZIP local header is truncated"))?;
        let local_name = self
            .bytes
            .get(local..name_end)
            .ok_or_else(|| failed("a ZIP local header name is truncated"))?;
        if local_name != entry.name.as_bytes() {
            return Err(failed(
                "a ZIP entry's local name does not match its central-directory name",
            ));
        }
        let data_at = name_end
            .checked_add(local_extra_len)
            .ok_or_else(|| failed("a ZIP local header is truncated"))?;
        let data_end = data_at
            .checked_add(entry.compressed)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| failed("a ZIP entry's compressed data is truncated"))?;
        let compressed = &self.bytes[data_at..data_end];
        let output = match entry.method {
            0 => {
                if entry.compressed != entry.uncompressed {
                    return Err(failed(
                        "a stored ZIP entry's sizes disagree; it was not read",
                    ));
                }
                compressed.to_vec()
            }
            _ => {
                let limit = u64::try_from(entry.uncompressed)
                    .unwrap_or(u64::MAX)
                    .saturating_add(1);
                let mut output = Vec::with_capacity(entry.uncompressed.min(64 * 1024));
                let mut decoder = DeflateDecoder::new(compressed).take(limit);
                decoder.read_to_end(&mut output).map_err(|error| {
                    failed(format!("a package part could not be inflated: {error}"))
                })?;
                if output.len() > entry.uncompressed {
                    return Err(failed(format!(
                        "the package part {name:?} expands beyond its declared size; it was not read"
                    )));
                }
                output
            }
        };
        if output.len() != entry.uncompressed {
            return Err(failed(format!(
                "the package part {name:?} did not inflate to its declared size"
            )));
        }
        *budget = budget.saturating_sub(output.len());
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "the read was cancelled"));
        }
        if out_of_time(deadline) {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the document reader reached its deadline while reading a part",
            ));
        }
        Ok(Some(output))
    }
}

/// One end-of-directory candidate whose cheap checks passed.
#[derive(Debug)]
struct EocdCandidate {
    at: usize,
    offset: usize,
    entries: usize,
    end: usize,
}

/// Find the end-of-central-directory signature, searching no further back than the largest
/// possible comment. Every signature position in that window is checked cheaply, and a candidate
/// is accepted only when walking its declared directory from its declared offset reaches its
/// declared end after exactly its declared entry count. Candidates whose declared comment ends
/// exactly at the end of the file are preferred, highest position first, matching how ZIP readers
/// scan backward, so a forged record planted before the real one cannot win.
///
/// All candidate offsets are resolved in one ascending sweep over their directory chains, so the
/// work for records forged into a comment — including records naming suffixes of the real
/// directory — stays proportional to the bytes walked, not candidates times bytes. A candidate
/// that declares more parts than the reader accepts is remembered separately: if nothing
/// validates, it is returned so `Package::parse` can report the documented `Unsupported` instead
/// of a parse failure.
fn find_eocd(bytes: &[u8]) -> Result<usize, Issue> {
    if bytes.len() < 22 {
        return Err(failed("the file is too small to be a ZIP package"));
    }
    let lowest = bytes.len().saturating_sub(MAX_EOCD_SEARCH);
    let highest = bytes.len() - 22;
    let mut at_end = Vec::new();
    let mut fitting = Vec::new();
    let mut over_cap_at_end = None;
    let mut over_cap_fitting = None;
    for at in (lowest..=highest).rev() {
        if read_u32(bytes, at) != Some(EOCD_SIGNATURE) {
            continue;
        }
        let Some((offset, entries, end)) = eocd_declared_directory(bytes, at) else {
            continue;
        };
        let comment_len = usize::from(read_u16(bytes, at + 20).unwrap_or(0));
        let Some(record_end) = at
            .checked_add(22)
            .and_then(|record_end| record_end.checked_add(comment_len))
            .filter(|record_end| *record_end <= bytes.len())
        else {
            continue;
        };
        let ends_at_eof = record_end == bytes.len();
        if entries > MAX_PACKAGE_PARTS {
            let slot = if ends_at_eof {
                &mut over_cap_at_end
            } else {
                &mut over_cap_fitting
            };
            slot.get_or_insert(at);
            continue;
        }
        let candidate = EocdCandidate {
            at,
            offset,
            entries,
            end,
        };
        if ends_at_eof {
            at_end.push(candidate);
        } else {
            fitting.push(candidate);
        }
    }
    let at_end_len = at_end.len();
    let mut candidates = at_end;
    candidates.extend(fitting);
    let matched = resolve_candidates(bytes, &candidates);
    if let Some(candidate) = candidates
        .iter()
        .take(at_end_len)
        .zip(&matched)
        .find(|(_, matched)| **matched)
        .map(|(candidate, _)| candidate)
    {
        return Ok(candidate.at);
    }
    if let Some(candidate) = candidates
        .iter()
        .skip(at_end_len)
        .zip(&matched[at_end_len..])
        .find(|(_, matched)| **matched)
        .map(|(candidate, _)| candidate)
    {
        return Ok(candidate.at);
    }
    if let Some(at) = over_cap_at_end.or(over_cap_fitting) {
        return Ok(at);
    }
    Err(failed("the document is not a ZIP package"))
}

/// The cheap structural checks around a candidate record: return the declared directory
/// `(offset, entries, end)` when it is non-empty and ends at the record itself.
fn eocd_declared_directory(bytes: &[u8], at: usize) -> Option<(usize, usize, usize)> {
    let entries = read_u16(bytes, at + 10)?;
    let size = read_u32(bytes, at + 12)?;
    let offset = read_u32(bytes, at + 16)?;
    if entries == u16::MAX || size == u32::MAX || offset == u32::MAX {
        let record = at
            .checked_sub(20)
            .and_then(|locator| read_u64(bytes, locator + 8))
            .and_then(|offset| usize::try_from(offset).ok())?;
        let (entries, size, offset) = zip64_directory(bytes, at).ok()?;
        if entries == 0 || offset.checked_add(size)? != record {
            return None;
        }
        return Some((offset, entries, record));
    }
    if entries == 0 {
        return None;
    }
    let offset = usize::try_from(offset).ok()?;
    let size = usize::try_from(size).ok()?;
    let end = offset.checked_add(size)?;
    if end != at || offset >= at {
        return None;
    }
    Some((offset, usize::from(entries), at))
}

/// Resolve every candidate against the directory chains, marking the ones whose declared entry
/// count lands exactly on their declared end (or a recognised trailer). Offsets are visited in
/// ascending order and every header position is walked at most once: a chain walked from its
/// lowest candidate offset resolves every candidate that starts later in the same chain, so
/// forged suffix offsets cost no extra walks.
fn resolve_candidates(bytes: &[u8], candidates: &[EocdCandidate]) -> Vec<bool> {
    let mut by_offset: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        by_offset.entry(candidate.offset).or_default().push(index);
    }
    let mut offsets: Vec<usize> = by_offset.keys().copied().collect();
    offsets.sort_unstable();
    let mut resolution = Resolution {
        candidates,
        by_offset,
        matched: vec![false; candidates.len()],
        resolved: HashSet::new(),
        probes: HashMap::new(),
        steps: MAX_EOCD_WALK_STEPS,
    };
    for offset in offsets {
        if resolution.resolved.contains(&offset) {
            continue;
        }
        resolve_chain(bytes, offset, &mut resolution);
    }
    resolution.matched
}

/// Mutable state shared across the one ascending sweep that resolves every candidate.
struct Resolution<'a> {
    candidates: &'a [EocdCandidate],
    by_offset: HashMap<usize, Vec<usize>>,
    matched: Vec<bool>,
    resolved: HashSet<usize>,
    probes: ZeroProbes,
    steps: usize,
}

/// Walk the directory chain from `start`, scheduling each candidate that starts at a header
/// position for the position after its declared entry count. The walk stops at the first
/// malformed or out-of-file header, when the work budget is spent, or at the end of the file.
fn resolve_chain(bytes: &[u8], start: usize, resolution: &mut Resolution<'_>) {
    let mut pending: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut cursor = start;
    let mut index = 0usize;
    loop {
        if resolution.by_offset.contains_key(&cursor) {
            resolution.resolved.insert(cursor);
            for &candidate in &resolution.by_offset[&cursor] {
                let entries = resolution.candidates[candidate].entries;
                if let Some(target) = index
                    .checked_add(entries)
                    .and_then(|target| target.checked_sub(1))
                {
                    pending.entry(target).or_default().push(candidate);
                }
            }
        }
        if resolution.steps == 0 {
            return;
        }
        if cursor.checked_add(46).is_none_or(|at| at > bytes.len())
            || read_u32(bytes, cursor) != Some(CENTRAL_SIGNATURE)
        {
            return;
        }
        let name_len = usize::from(read_u16(bytes, cursor + 28).unwrap_or(0));
        let extra_len = usize::from(read_u16(bytes, cursor + 30).unwrap_or(0));
        let comment_len = usize::from(read_u16(bytes, cursor + 32).unwrap_or(0));
        let Some(next) = cursor
            .checked_add(46)
            .and_then(|at| at.checked_add(name_len))
            .and_then(|at| at.checked_add(extra_len))
            .and_then(|at| at.checked_add(comment_len))
            .filter(|next| *next <= bytes.len())
        else {
            return;
        };
        resolution.steps -= 1;
        if let Some(list) = pending.remove(&index) {
            for candidate in list {
                let end = resolution.candidates[candidate].end;
                resolution.matched[candidate] = next == end
                    || (next < end
                        && directory_trailer_matches(
                            bytes,
                            next,
                            end,
                            &mut resolution.probes,
                            &mut resolution.steps,
                        ));
            }
        }
        cursor = next;
        index += 1;
        if cursor >= bytes.len() {
            return;
        }
    }
}

/// Whether the record at `at` describes a non-empty central directory that fills exactly the
/// bytes before it. An empty record is refused, and the declared entry count must equal a full
/// walk of the headers from `offset` to `at`, so a forged record planted in a comment cannot
/// point at the real directory with a longer declared size. An OOXML package always has entries.
#[cfg(test)]
fn eocd_directory_matches(bytes: &[u8], at: usize) -> bool {
    let Some((offset, entries, end)) = eocd_declared_directory(bytes, at) else {
        return false;
    };
    let candidate = EocdCandidate {
        at,
        offset,
        entries,
        end,
    };
    resolve_candidates(bytes, &[candidate])[0]
}

/// Results of zero-padding probes, keyed by their start position: `(examined_to, first_non_zero)`.
/// Every candidate whose directory walk ends at the same position shares one scan.
type ZeroProbes = HashMap<usize, (usize, Option<usize>)>;

/// Whether the bytes after the declared entries but inside the declared directory are recognised
/// trailing records: the central-directory digital signature (`PK\x05\x05`) and zero padding.
/// `Package::parse` accepts these after the entries, so the end-of-directory check must too. An
/// embedded end-of-directory record and comment is not a recognised trailer. Probe results are
/// cached by start position and every examined byte is charged to `steps`, so forged records
/// sharing the real directory's walk end cost one probe rather than one scan each.
fn directory_trailer_matches(
    bytes: &[u8],
    mut at: usize,
    end: usize,
    probes: &mut ZeroProbes,
    steps: &mut usize,
) -> bool {
    while at < end {
        match first_non_zero(bytes, at, end, probes, steps) {
            Ok(None) => return true,
            Ok(Some(position)) if position == at => {}
            Ok(Some(_)) | Err(()) => return false,
        }
        if read_u32(bytes, at) != Some(DIGITAL_SIGNATURE) {
            return false;
        }
        let Some(size) = read_u16(bytes, at + 4).map(usize::from) else {
            return false;
        };
        let Some(next) = at
            .checked_add(6)
            .and_then(|next| next.checked_add(size))
            .filter(|next| *next <= end)
        else {
            return false;
        };
        at = next;
    }
    at == end
}

/// Find the first non-zero byte in `bytes[at..end]`, extending the cached probe for `at` by at
/// most the remaining budget. Returns `Ok(None)` when the whole range is zero, `Err(())` when the
/// budget ran out before the range was examined. Every newly examined byte is charged to `steps`.
fn first_non_zero(
    bytes: &[u8],
    at: usize,
    end: usize,
    probes: &mut ZeroProbes,
    steps: &mut usize,
) -> Result<Option<usize>, ()> {
    let (examined_to, first) = probes.entry(at).or_insert((at, None));
    if let Some(position) = *first {
        return Ok((position < end).then_some(position));
    }
    if *examined_to >= end {
        return Ok(None);
    }
    if *steps == 0 {
        return Err(());
    }
    let limit = end.min(examined_to.saturating_add(*steps));
    let found = bytes
        .get(*examined_to..limit)
        .unwrap_or_default()
        .iter()
        .position(|byte| *byte != 0);
    // Charge only the bytes actually examined: through the first non-zero byte, or the whole
    // allowed range when every byte is zero.
    let examined = found.map_or(limit - *examined_to, |offset| offset + 1);
    *steps -= examined;
    match found {
        Some(offset) => {
            let position = *examined_to + offset;
            *first = Some(position);
            *examined_to = position + 1;
            Ok(Some(position))
        }
        None => {
            *examined_to = limit;
            if limit == end { Ok(None) } else { Err(()) }
        }
    }
}

/// Read the ZIP64 end-of-central-directory values when the classic record carries `0xFFFF`
/// markers. Entry-level ZIP64 sizes stay unsupported because the package file is capped well
/// below 4 GiB.
fn zip64_directory(bytes: &[u8], eocd: usize) -> Result<(usize, usize, usize), Issue> {
    let locator = eocd
        .checked_sub(20)
        .ok_or_else(|| failed("the ZIP64 directory locator is missing"))?;
    if read_u32(bytes, locator) != Some(ZIP64_LOCATOR_SIGNATURE) {
        return Err(failed("the ZIP64 directory locator is missing"));
    }
    if read_u32(bytes, locator + 4) != Some(0) {
        return Err(unsupported("the ZIP64 directory names another disk"));
    }
    let record = read_u64(bytes, locator + 8)
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or_else(|| failed("the ZIP64 directory offset is invalid"))?;
    if read_u32(bytes, record) != Some(ZIP64_EOCD_SIGNATURE) {
        return Err(failed("the ZIP64 end-of-directory record is missing"));
    }
    if read_u32(bytes, record + 16) != Some(0) || read_u32(bytes, record + 20) != Some(0) {
        return Err(unsupported("the ZIP64 directory spans more than one disk"));
    }
    let entries = read_u64(bytes, record + 32)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| failed("the ZIP64 entry count is invalid"))?;
    let size = read_u64(bytes, record + 40)
        .and_then(|size| usize::try_from(size).ok())
        .ok_or_else(|| failed("the ZIP64 directory size is invalid"))?;
    let offset = read_u64(bytes, record + 48)
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or_else(|| failed("the ZIP64 directory offset is invalid"))?;
    Ok((entries, size, offset))
}

fn out_of_time(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

fn failed(message: impl Into<String>) -> Issue {
    Issue::new(IssueKind::Failed, message)
}

fn unsupported(message: impl Into<String>) -> Issue {
    Issue::new(IssueKind::Unsupported, message)
}

fn slice_at(bytes: &[u8], at: usize, len: usize) -> Option<&[u8]> {
    let end = at.checked_add(len)?;
    bytes.get(at..end)
}

fn read_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(slice_at(bytes, at, 2)?.try_into().ok()?))
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(slice_at(bytes, at, 4)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(slice_at(bytes, at, 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::io::Write;

    struct TestEntry<'a> {
        name: &'a str,
        compressed: Vec<u8>,
        method: u16,
        flags: u16,
        declared: u32,
    }

    impl<'a> TestEntry<'a> {
        fn stored(name: &'a str, data: &'a [u8]) -> Self {
            Self {
                name,
                compressed: data.to_vec(),
                method: 0,
                flags: 0,
                declared: data.len() as u32,
            }
        }

        fn deflated(name: &'a str, data: &'a [u8]) -> Self {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(data).unwrap();
            let compressed = encoder.finish().unwrap();
            Self {
                name,
                compressed,
                method: 8,
                flags: 0,
                declared: data.len() as u32,
            }
        }
    }

    fn build(entries: &[TestEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for entry in entries {
            let offset = out.len() as u32;
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&entry.flags.to_le_bytes());
            out.extend_from_slice(&entry.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(entry.compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&entry.declared.to_le_bytes());
            out.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(entry.name.as_bytes());
            out.extend_from_slice(&entry.compressed);

            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&entry.flags.to_le_bytes());
            central.extend_from_slice(&entry.method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(entry.compressed.len() as u32).to_le_bytes());
            central.extend_from_slice(&entry.declared.to_le_bytes());
            central.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(entry.name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        out.extend_from_slice(&central);
        let directory_size = out.len() as u32 - directory_offset;
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&directory_size.to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn read_part(bytes: &[u8], name: &str) -> Result<Option<Vec<u8>>, Issue> {
        let package = Package::parse(bytes)?;
        let mut budget = MAX_DECOMPRESSED_BYTES;
        package.read(name, None, &Cancel::default(), &mut budget)
    }

    #[test]
    fn a_non_utf8_entry_name_is_skipped_without_failing_the_package() {
        let mut bytes = build(&[
            TestEntry::stored("good.xml", b"data"),
            TestEntry::stored("z", b"data"),
        ]);
        for byte in &mut bytes {
            if *byte == b'z' {
                *byte = 0xFF;
            }
        }
        let package = Package::parse(&bytes).expect("a legacy-coded entry is skipped");
        assert!(package.has("good.xml"));
        assert_eq!(package.names().collect::<Vec<_>>(), vec!["good.xml"]);
    }

    #[test]
    fn an_eocd_signature_in_the_archive_comment_is_not_the_record() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let entries = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]);
        let directory = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]);
        let mut comment = b"note ".to_vec();
        // A complete 22-byte EOCD record planted in the comment, ending at EOF and pointing at
        // the real directory with a size that reaches the planted record.
        let fake_at = bytes.len() + comment.len();
        let fake_size = fake_at as u32 - directory;
        comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        comment.extend_from_slice(&0u16.to_le_bytes());
        comment.extend_from_slice(&0u16.to_le_bytes());
        comment.extend_from_slice(&entries.to_le_bytes());
        comment.extend_from_slice(&entries.to_le_bytes());
        comment.extend_from_slice(&fake_size.to_le_bytes());
        comment.extend_from_slice(&directory.to_le_bytes());
        comment.extend_from_slice(&0u16.to_le_bytes());
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert!(!eocd_directory_matches(&bytes, fake_at));
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn a_comment_full_of_eocd_signatures_does_not_hide_the_record() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let mut comment = Vec::new();
        for _ in 0..100 {
            comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        }
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn forged_records_in_the_comment_cannot_starve_the_real_record() {
        let entries = (0..400)
            .map(|_| TestEntry::stored("word/document.xml", b"x"))
            .collect::<Vec<_>>();
        let mut bytes = build(&entries);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let directory = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]);
        let records = 2_900usize;
        let mut comment = Vec::with_capacity(records * 22);
        for index in 0..records {
            // Every forged record ends at EOF and declares the real directory with a size that
            // reaches its own position, so all of its cheap checks pass.
            let fake_at = eocd + 22 + index * 22;
            let fake_size = fake_at as u32 - directory;
            let fake_comment = (bytes.len() + records * 22 - fake_at - 22) as u16;
            comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&400u16.to_le_bytes());
            comment.extend_from_slice(&400u16.to_le_bytes());
            comment.extend_from_slice(&fake_size.to_le_bytes());
            comment.extend_from_slice(&directory.to_le_bytes());
            comment.extend_from_slice(&fake_comment.to_le_bytes());
        }
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"x"
        );
    }

    #[test]
    fn an_earlier_complete_eocd_does_not_win_over_the_real_one() {
        let real = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let real_eocd = real
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let directory = u32::from_le_bytes([
            real[real_eocd + 16],
            real[real_eocd + 17],
            real[real_eocd + 18],
            real[real_eocd + 19],
        ]) as usize;
        // A complete fake directory and EOCD before the real package; ZIP readers take the last
        // record, so the real record must win even though the fake one fully validates.
        let mut bytes = real[directory..real_eocd].to_vec();
        let fake_at = bytes.len();
        bytes.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&(fake_at as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        let prefix = bytes.len() as u32;
        let mut local_and_directory = real[..real_eocd].to_vec();
        let local_offset = u32::from_le_bytes([
            local_and_directory[directory + 42],
            local_and_directory[directory + 43],
            local_and_directory[directory + 44],
            local_and_directory[directory + 45],
        ]);
        local_and_directory[directory + 42..directory + 46]
            .copy_from_slice(&(local_offset + prefix).to_le_bytes());
        bytes.extend_from_slice(&local_and_directory);
        let real_at = bytes.len();
        let mut record = real[real_eocd..].to_vec();
        record[16..20].copy_from_slice(&(directory as u32 + prefix).to_le_bytes());
        bytes.extend_from_slice(&record);
        // Give the fake record a comment that reaches EOF, so it is an at-EOF candidate too and
        // only the highest-first order can keep it from winning.
        let comment_len = (bytes.len() - fake_at - 22) as u16;
        bytes[fake_at + 20..fake_at + 22].copy_from_slice(&comment_len.to_le_bytes());
        assert_eq!(find_eocd(&bytes).unwrap(), real_at);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn forged_comment_records_with_distinct_offsets_do_not_hide_the_record() {
        let entries = (0..10_000)
            .map(|_| TestEntry::stored("a", b"x"))
            .collect::<Vec<_>>();
        let mut bytes = build(&entries);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let directory = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]);
        // Each forged record points at a different suffix of the real directory and asks for all
        // remaining headers, so per-offset caching alone would walk every suffix.
        let header = 46 + "a".len() as u32;
        let records = 2_900usize;
        let mut comment = Vec::with_capacity(records * 22);
        for index in 0..records {
            let suffix = index % 10_000;
            let offset = directory + suffix as u32 * header;
            let fake_at = eocd + 22 + index * 22;
            let fake_size = fake_at as u32 - offset;
            let fake_comment = (bytes.len() + records * 22 - fake_at - 22) as u16;
            comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&(10_000 - suffix as u16).to_le_bytes());
            comment.extend_from_slice(&(10_000 - suffix as u16).to_le_bytes());
            comment.extend_from_slice(&fake_size.to_le_bytes());
            comment.extend_from_slice(&offset.to_le_bytes());
            comment.extend_from_slice(&fake_comment.to_le_bytes());
        }
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(read_part(&bytes, "a").unwrap().unwrap(), b"x");
    }

    #[test]
    fn forged_trailers_do_not_starve_a_legitimate_trailer() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let directory = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]);
        let trailer = [0x50, 0x4b, 0x05, 0x05, 0x04, 0x00, b's', b'i', b'g', b'n'];
        bytes.splice(eocd..eocd, trailer.iter().copied());
        let eocd = eocd + trailer.len();
        let size = u32::from_le_bytes([
            bytes[eocd + 12],
            bytes[eocd + 13],
            bytes[eocd + 14],
            bytes[eocd + 15],
        ]) + trailer.len() as u32;
        bytes[eocd + 12..eocd + 16].copy_from_slice(&size.to_le_bytes());
        let records = 2_900usize;
        let mut comment = Vec::with_capacity(records * 22);
        for index in 0..records {
            let fake_at = eocd + 22 + index * 22;
            let fake_size = fake_at as u32 - directory;
            let fake_comment = (bytes.len() + records * 22 - fake_at - 22) as u16;
            comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&1u16.to_le_bytes());
            comment.extend_from_slice(&1u16.to_le_bytes());
            comment.extend_from_slice(&fake_size.to_le_bytes());
            comment.extend_from_slice(&directory.to_le_bytes());
            comment.extend_from_slice(&fake_comment.to_le_bytes());
        }
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn forged_records_do_not_starve_a_zero_padded_trailer() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let directory = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]);
        let padding = vec![0u8; 100_000];
        bytes.splice(eocd..eocd, padding.iter().copied());
        let eocd = eocd + padding.len();
        let size = u32::from_le_bytes([
            bytes[eocd + 12],
            bytes[eocd + 13],
            bytes[eocd + 14],
            bytes[eocd + 15],
        ]) + padding.len() as u32;
        bytes[eocd + 12..eocd + 16].copy_from_slice(&size.to_le_bytes());
        let records = 2_900usize;
        let mut comment = Vec::with_capacity(records * 22);
        for index in 0..records {
            let fake_at = eocd + 22 + index * 22;
            let fake_size = fake_at as u32 - directory;
            let fake_comment = (bytes.len() + records * 22 - fake_at - 22) as u16;
            comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&1u16.to_le_bytes());
            comment.extend_from_slice(&1u16.to_le_bytes());
            comment.extend_from_slice(&fake_size.to_le_bytes());
            comment.extend_from_slice(&directory.to_le_bytes());
            comment.extend_from_slice(&fake_comment.to_le_bytes());
        }
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn forged_trailers_do_not_hide_the_real_record() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let entries = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]);
        let directory = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]);
        let records = 2_900usize;
        let mut comment = Vec::with_capacity(records * 22);
        for index in 0..records {
            let fake_at = eocd + 22 + index * 22;
            let fake_size = fake_at as u32 - directory;
            let fake_comment = (bytes.len() + records * 22 - fake_at - 22) as u16;
            comment.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&0u16.to_le_bytes());
            comment.extend_from_slice(&entries.to_le_bytes());
            comment.extend_from_slice(&entries.to_le_bytes());
            comment.extend_from_slice(&fake_size.to_le_bytes());
            comment.extend_from_slice(&directory.to_le_bytes());
            comment.extend_from_slice(&fake_comment.to_le_bytes());
        }
        bytes[eocd + 20..eocd + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&comment);
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn a_zero_padded_directory_is_accepted() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let padding = vec![0u8; 100_000];
        bytes.splice(eocd..eocd, padding.iter().copied());
        let eocd = eocd + padding.len();
        let size = u32::from_le_bytes([
            bytes[eocd + 12],
            bytes[eocd + 13],
            bytes[eocd + 14],
            bytes[eocd + 15],
        ]) + padding.len() as u32;
        bytes[eocd + 12..eocd + 16].copy_from_slice(&size.to_le_bytes());
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn a_zero_probe_charges_only_the_bytes_it_examines() {
        let bytes = [0, 0, 7, 0, 0, 0];
        let mut probes = HashMap::new();
        let mut steps = 100;
        assert_eq!(
            first_non_zero(&bytes, 0, bytes.len(), &mut probes, &mut steps),
            Ok(Some(2))
        );
        assert_eq!(steps, 97);
        let mut steps = 100;
        assert_eq!(
            first_non_zero(&bytes, 0, bytes.len(), &mut probes, &mut steps),
            Ok(Some(2))
        );
        assert_eq!(steps, 100);
    }

    #[test]
    fn a_package_over_the_part_cap_is_unsupported() {
        let entries = (0..=MAX_PACKAGE_PARTS)
            .map(|_| TestEntry::stored("word/document.xml", b"x"))
            .collect::<Vec<_>>();
        let error = Package::parse(&build(&entries)).unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported);
        assert!(error.message.contains("package parts"), "{}", error.message);
    }

    #[test]
    fn a_zip64_package_over_the_part_cap_is_unsupported() {
        let entries = 70_000u64;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
        bytes.extend_from_slice(&44u64.to_le_bytes());
        bytes.extend_from_slice(&45u16.to_le_bytes());
        bytes.extend_from_slice(&45u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&entries.to_le_bytes());
        bytes.extend_from_slice(&entries.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&u16::MAX.to_le_bytes());
        bytes.extend_from_slice(&u16::MAX.to_le_bytes());
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        let error = Package::parse(&bytes).unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported, "{}", error.message);
        assert!(error.message.contains("package parts"), "{}", error.message);
    }

    #[test]
    fn a_central_directory_digital_signature_after_the_entries_is_accepted() {
        let mut bytes = build(&[TestEntry::stored("word/document.xml", b"<w:document/>")]);
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .expect("the end-of-directory record");
        let trailer = [0x50, 0x4b, 0x05, 0x05, 0x04, 0x00, b's', b'i', b'g', b'n'];
        bytes.splice(eocd..eocd, trailer.iter().copied());
        let eocd = eocd + trailer.len();
        let size = u32::from_le_bytes([
            bytes[eocd + 12],
            bytes[eocd + 13],
            bytes[eocd + 14],
            bytes[eocd + 15],
        ]) + trailer.len() as u32;
        bytes[eocd + 12..eocd + 16].copy_from_slice(&size.to_le_bytes());
        assert_eq!(find_eocd(&bytes).unwrap(), eocd);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
    }

    #[test]
    fn a_stored_and_a_deflated_part_round_trip() {
        let bytes = build(&[
            TestEntry::stored("word/document.xml", b"<w:document/>"),
            TestEntry::deflated("docProps/core.xml", b"<cp:coreProperties/>"),
        ]);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"<w:document/>"
        );
        assert_eq!(
            read_part(&bytes, "docProps/core.xml").unwrap().unwrap(),
            b"<cp:coreProperties/>"
        );
        assert_eq!(read_part(&bytes, "missing.xml").unwrap(), None);
    }

    #[test]
    fn a_later_duplicate_name_shadows_an_earlier_one() {
        let bytes = build(&[
            TestEntry::stored("word/document.xml", b"first"),
            TestEntry::stored("word/document.xml", b"second"),
        ]);
        assert_eq!(
            read_part(&bytes, "word/document.xml").unwrap().unwrap(),
            b"second"
        );
    }

    #[test]
    fn an_encrypted_entry_is_refused() {
        let mut entry = TestEntry::stored("word/document.xml", b"secret");
        entry.flags = 0x0001;
        let error = read_part(&build(&[entry]), "word/document.xml").unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported);
        assert!(error.message.contains("encrypted"), "{}", error.message);
    }

    #[test]
    fn an_unknown_compression_method_is_refused() {
        let mut entry = TestEntry::stored("word/document.xml", b"data");
        entry.method = 12;
        let error = read_part(&build(&[entry]), "word/document.xml").unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported);
        assert!(
            error.message.contains("compression method"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_entry_that_expands_past_its_declared_size_is_refused() {
        let mut entry = TestEntry::deflated("word/document.xml", &[b'a'; 1024]);
        entry.declared = 8;
        let error = read_part(&build(&[entry]), "word/document.xml").unwrap_err();
        assert_eq!(error.kind, IssueKind::Failed);
        assert!(error.message.contains("declared size"), "{}", error.message);
    }

    #[test]
    fn an_oversized_declared_part_is_refused_before_inflating() {
        let mut entry = TestEntry::stored("word/document.xml", b"tiny");
        entry.declared = (MAX_PART_BYTES + 1) as u32;
        // The local header must still be readable; only the declared size is checked first.
        let error = read_part(&build(&[entry]), "word/document.xml").unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported);
        assert!(error.message.contains("MiB"), "{}", error.message);
    }

    #[test]
    fn a_part_that_exceeds_the_read_budget_is_refused() {
        let bytes = build(&[TestEntry::stored("part.xml", b"0123456789")]);
        let package = Package::parse(&bytes).unwrap();
        let mut budget = 4;
        let error = package
            .read("part.xml", None, &Cancel::default(), &mut budget)
            .unwrap_err();
        assert_eq!(error.kind, IssueKind::Unsupported);
        assert!(error.message.contains("budget"), "{}", error.message);
    }

    #[test]
    fn a_file_that_is_not_zip_is_a_failure() {
        let error = Package::parse(b"not a zip").unwrap_err();
        assert_eq!(error.kind, IssueKind::Failed);
    }

    #[test]
    fn cancelled_and_expired_reads_stop() {
        let bytes = build(&[TestEntry::stored("part.xml", b"data")]);
        let package = Package::parse(&bytes).unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        let mut budget = MAX_DECOMPRESSED_BYTES;
        let error = package
            .read("part.xml", None, &cancel, &mut budget)
            .unwrap_err();
        assert_eq!(error.kind, IssueKind::Cancelled);
        let past = Instant::now().checked_sub(std::time::Duration::from_secs(1));
        let error = package
            .read("part.xml", past, &Cancel::default(), &mut budget)
            .unwrap_err();
        assert_eq!(error.kind, IssueKind::OverBudget);
    }
}
