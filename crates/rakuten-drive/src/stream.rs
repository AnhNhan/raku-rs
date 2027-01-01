//! Unzip-as-we-go for Rakuten's server-generated archive: bytes in, files out, no temp `.zip`.
//!
//! The server zip is written for a non-seekable client: every local header carries
//! `flags = 0x0808` (data descriptor + UTF-8 names), `method = 0` (stored) and zero
//! CRC / sizes, the real values trail each entry in a data descriptor, and the response
//! has no `Content-Length`. `zip::ZipStreamReader` refuses that ("file length is not
//! available in the local header"), so this module does the framing itself:
//!
//! * **Stored + descriptor** — the entry ends where a data descriptor is immediately
//!   followed by the next record signature *and* its length fields equal the number of
//!   bytes seen. The CRC-32 is then checked separately, so a corrupt entry is reported
//!   (`crc_failed`) instead of derailing the framing.
//! * **Deflate** — the stream is self-terminating; the descriptor is read right after it.
//! * **Known sizes** (no descriptor) — read exactly that many bytes.
//! * The **central directory** at the end is parsed and cross-checked against every entry
//!   seen on the way (names, CRC-32s, sizes, count): [`ExtractReport::central_directory_ok`].
//!
//! Each entry streams into a `.rakuten-part-N` file beside its destination while CRC-32 and
//! SHA-256 are computed on the fly; when the entry ends it is renamed into place or
//! discarded, applying the same dedupe rules as [`crate::extract::extract_zip`]. At most
//! one entry is in flight and memory stays at one network chunk, whatever the archive size.
//!
//! [`extract_zip_stream`] wires the extractor to a live download: feed it a
//! [`crate::fetch::Fetcher`] and a transfer, and files land as the bytes arrive. A
//! transport failure **restarts the stream** (bounded by [`crate::fetch::FetchOptions::zip_retries`])
//! and a restarted pass skips the entries the dead pass already placed — the bytes still
//! have to arrive (the archive endpoint ignores `Range`), but nothing already on disk is
//! rewritten. A [`ResumeIndex`] extends the same skipping across runs (`--skip-existing`).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use flate2::{Decompress, FlushDecompress, Status};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::api::{FileEntry, TransferMeta};
use crate::extract::{
    disambiguate, normalize_name, safe_join, ws_count, ExtractError, ExtractReport, Seen,
};
use crate::fetch::{FetchError, Fetcher};

const SIG_LOCAL: &[u8; 4] = b"PK\x03\x04";
const SIG_DESC: &[u8; 4] = b"PK\x07\x08";
const SIG_CD: &[u8; 4] = b"PK\x01\x02";
const SIG_EOCD: &[u8; 4] = b"PK\x05\x06";
const SIG_Z64_EOCD: &[u8; 4] = b"PK\x06\x06";
const SIG_Z64_LOC: &[u8; 4] = b"PK\x06\x07";

/// Bytes kept back from the file until the next record signature is ruled out, so a data
/// descriptor (up to 24 bytes) never straddles bytes that were already written.
const HOLD: usize = 32;
const OUT_BUF: usize = 64 * 1024;
const WRITE_BUF: usize = 256 * 1024;

/// What happened to one archive entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryOutcome {
    /// Written to disk under its own name.
    Extracted,
    /// Same name as an earlier entry but different content: kept as `name (1).ext`.
    Renamed,
    /// Byte-identical to an earlier entry of the same (or whitespace-variant) name: dropped.
    Deduped,
    /// Already on disk at the expected size: the bytes were received and verified against
    /// the archive, but **not rewritten** (stream restart or [`ResumeIndex`]).
    Unchanged,
    /// CRC-32 did not match the descriptor: not kept.
    CrcFailed,
    /// Path would escape the output directory: not kept.
    SkippedUnsafe,
    /// A folder entry.
    Directory,
}

/// Reported once per entry, as soon as it has been fully read.
#[derive(Debug, Clone)]
pub struct EntryEvent {
    /// The entry's name inside the archive.
    pub name: String,
    /// Where it was written (`None` for dropped entries).
    pub dest: Option<PathBuf>,
    /// Uncompressed size in bytes.
    pub size: u64,
    pub outcome: EntryOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Expecting a record signature (local header, or the start of the central directory).
    Header,
    /// Stored entry of unknown length, terminated by a data descriptor.
    Stored,
    /// Stored entry whose length the local header gave.
    Known,
    /// Deflated entry.
    Inflate,
    /// Reading central-directory records up to the end-of-central-directory record.
    CentralDir,
    Done,
}

#[derive(Debug)]
struct Record {
    name: String,
    crc: u32,
    size: u64,
}

struct Entry {
    name: String,
    /// `None` when the path is unsafe.
    dest: Option<PathBuf>,
    is_dir: bool,
    part: Option<PathBuf>,
    writer: Option<BufWriter<File>>,
    /// `Some(size)` when a matching file was already on disk: hash the stream, write nothing.
    resume_size: Option<u64>,
    crc: crc32fast::Hasher,
    sha: Sha256,
    written: u64,
    has_descriptor: bool,
    hdr_crc: u32,
    remaining: u64,
    inflater: Option<Decompress>,
    inflate_done: bool,
}

impl Entry {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.crc.update(data);
        self.sha.update(data);
        self.written += data.len() as u64;
        if let Some(w) = self.writer.as_mut() {
            w.write_all(data)?;
        }
        Ok(())
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        // An entry that was never placed (error, truncation, dedupe, bad CRC) leaves nothing behind.
        self.writer.take();
        if let Some(part) = self.part.take() {
            let _ = fs::remove_file(part);
        }
    }
}

/// Entries the caller believes are already on disk, as `normalized name -> size`.
///
/// The stream extractor receives every byte of the archive regardless (the endpoint
/// ignores `Range`), but for a name in this index whose file is present at the expected
/// size it hashes the stream, checks it against the archive, and writes nothing — so a
/// restart or a re-run costs reads instead of a full rewrite of the transfer.
///
/// Two sources feed it:
/// * a dead pass's own placements (those files were CRC-verified as they were written);
/// * the transfer's file list, for `--skip-existing` across runs — same trust rule as
///   [`crate::fetch::FetchOptions::skip_existing`]: an exact size match, which holds
///   because partial files are always removed.
#[derive(Debug, Clone, Default)]
pub struct ResumeIndex {
    sizes: HashMap<String, u64>,
}

impl ResumeIndex {
    /// An index that never skips anything.
    pub fn new() -> Self {
        Self::default()
    }

    /// From the transfer's own list. Names whose whitespace variants map to more than one
    /// size are dropped: they cannot be told apart, so nothing is skipped for them.
    pub fn from_files(files: &[FileEntry]) -> Self {
        let mut sizes = HashMap::new();
        let mut ambiguous = HashSet::new();
        for f in files {
            let key = normalize_name(&f.path);
            if ambiguous.contains(&key) {
                continue;
            }
            match sizes.get(&key) {
                Some(&seen) if seen != f.size => {
                    sizes.remove(&key);
                    ambiguous.insert(key);
                }
                Some(_) => {}
                None => {
                    sizes.insert(key, f.size);
                }
            }
        }
        Self { sizes }
    }

    /// Add entries placed by an earlier pass (restart), overriding nothing: same names
    /// carry the same sizes.
    fn merge(&mut self, placed: HashMap<String, u64>) {
        self.sizes.extend(placed);
    }

    pub fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    /// Number of names this index can skip.
    pub fn len(&self) -> usize {
        self.sizes.len()
    }

    fn expected(&self, entry_name: &str) -> Option<u64> {
        self.sizes.get(&normalize_name(entry_name)).copied()
    }
}

fn file_len(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

/// Incremental extractor: [`feed`](Self::feed) network chunks, then [`finish`](Self::finish).
/// Blocking file I/O; drive it from `spawn_blocking`.
pub struct StreamExtractor {
    out_dir: PathBuf,
    on_entry: Box<dyn FnMut(&EntryEvent) + Send>,
    resume: ResumeIndex,
    /// `normalized name -> size` of every file this run left on disk (placed or skipped),
    /// handed to the next pass so a restart does not rewrite them.
    placed: HashMap<String, u64>,
    pending: Vec<u8>,
    scan: usize,
    state: State,
    cur: Option<Entry>,
    outbuf: Vec<u8>,
    report: ExtractReport,
    seen: HashMap<String, Seen>,
    locals: Vec<Record>,
    cd: Vec<Record>,
    eocd_total: Option<u16>,
    part_seq: u64,
}

impl StreamExtractor {
    /// Extract into `out_dir` (created if missing). `on_entry` runs once per finished entry.
    pub fn new(
        out_dir: &Path,
        on_entry: Box<dyn FnMut(&EntryEvent) + Send>,
    ) -> Result<Self, ExtractError> {
        Self::with_resume(out_dir, on_entry, ResumeIndex::new())
    }

    /// As [`new`](Self::Self::new), but skipping the entries [`resume`](ResumeIndex) vouches
    /// for (received, verified against the archive, never rewritten).
    pub fn with_resume(
        out_dir: &Path,
        on_entry: Box<dyn FnMut(&EntryEvent) + Send>,
        resume: ResumeIndex,
    ) -> Result<Self, ExtractError> {
        fs::create_dir_all(out_dir)?;
        Ok(Self {
            out_dir: out_dir.to_path_buf(),
            on_entry,
            resume,
            placed: HashMap::new(),
            pending: Vec::new(),
            scan: 0,
            state: State::Header,
            cur: None,
            outbuf: vec![0u8; OUT_BUF],
            report: ExtractReport::default(),
            seen: HashMap::new(),
            locals: Vec::new(),
            cd: Vec::new(),
            eocd_total: None,
            part_seq: 0,
        })
    }

    /// Files this run left on disk (`name -> size`), for seeding a restarted pass.
    pub fn placed(&self) -> &HashMap<String, u64> {
        &self.placed
    }

    /// Consume the next chunk of the archive. Entries complete (and land on disk) as their
    /// last byte arrives.
    pub fn feed(&mut self, data: &[u8]) -> Result<(), ExtractError> {
        if self.state == State::Done {
            return Ok(());
        }
        self.pending.extend_from_slice(data);
        loop {
            let progressed = match self.state {
                State::Header => self.step_header()?,
                State::Stored => self.step_stored()?,
                State::Known => self.step_known()?,
                State::Inflate => self.step_inflate()?,
                State::CentralDir => self.step_central_dir()?,
                State::Done => {
                    self.pending.clear();
                    return Ok(());
                }
            };
            if !progressed {
                return Ok(());
            }
        }
    }

    /// Signal end of input. Fails when the archive stopped before its end-of-central-directory
    /// record, i.e. the download was cut short.
    pub fn finish(self) -> Result<ExtractReport, ExtractError> {
        if self.state != State::Done {
            let ctx = match &self.cur {
                Some(e) => format!("inside entry {:?}", e.name),
                None => "before the central directory".to_string(),
            };
            return Err(ExtractError::Truncated(ctx));
        }
        Ok(self.report)
    }

    fn emit(&mut self, name: &str, dest: Option<PathBuf>, size: u64, outcome: EntryOutcome) {
        (self.on_entry)(&EntryEvent {
            name: name.to_string(),
            dest,
            size,
            outcome,
        });
    }

    // ---- record headers -------------------------------------------------------------

    fn step_header(&mut self) -> Result<bool, ExtractError> {
        if self.pending.len() < 4 {
            return Ok(false);
        }
        let sig: [u8; 4] = self.pending[..4].try_into().expect("4 bytes");
        if &sig == SIG_LOCAL {
            if self.pending.len() < 30 {
                return Ok(false);
            }
            let p = &self.pending;
            let flags = u16le(p, 6);
            let method = u16le(p, 8);
            let crc = u32le(p, 14);
            let csize = u32le(p, 18);
            let fnlen = u16le(p, 26) as usize;
            let exlen = u16le(p, 28) as usize;
            let total = 30 + fnlen + exlen;
            if p.len() < total {
                return Ok(false);
            }
            let name = String::from_utf8_lossy(&p[30..30 + fnlen]).into_owned();
            self.pending.drain(..total);
            self.scan = 0;
            self.begin_entry(name, flags, method, crc, csize)?;
            Ok(true)
        } else if &sig == SIG_CD || &sig == SIG_EOCD || &sig == SIG_Z64_EOCD {
            self.state = State::CentralDir;
            Ok(true)
        } else {
            Err(ExtractError::Malformed(format!(
                "unexpected record signature {sig:02x?} after {} entries",
                self.locals.len()
            )))
        }
    }

    fn begin_entry(
        &mut self,
        name: String,
        flags: u16,
        method: u16,
        crc: u32,
        csize: u32,
    ) -> Result<(), ExtractError> {
        if flags & 1 != 0 {
            return Err(ExtractError::Unsupported(format!(
                "encrypted entry {name:?}"
            )));
        }
        let has_descriptor = flags & 8 != 0;
        let next = match (method, has_descriptor) {
            (0, true) => State::Stored,
            (0, false) => State::Known,
            (8, _) => State::Inflate,
            (m, _) => {
                return Err(ExtractError::Unsupported(format!(
                    "compression method {m} in entry {name:?}"
                )))
            }
        };
        if next == State::Known && csize == u32::MAX {
            return Err(ExtractError::Unsupported(format!(
                "zip64 sizes without a data descriptor in entry {name:?}"
            )));
        }

        let is_dir = name.ends_with('/');
        let dest = safe_join(&self.out_dir, name.trim_end_matches('/')).ok();
        // Already on disk at the indexed size: still read the stream (framing and CRC need
        // it) but open no part file, so nothing good on disk is rewritten.
        let resume_size = (!is_dir)
            .then(|| dest.as_ref().zip(self.resume.expected(&name)))
            .flatten()
            .filter(|(dest, want)| want == &file_len(dest).unwrap_or(u64::MAX))
            .map(|(_, want)| want);
        let (part, writer) = match (&dest, is_dir, resume_size) {
            (Some(dest), false, None) => {
                let parent = dest.parent().unwrap_or(&self.out_dir);
                fs::create_dir_all(parent)?;
                self.part_seq += 1;
                let part = parent.join(format!(".rakuten-part-{}", self.part_seq));
                let file = File::create(&part)?;
                (Some(part), Some(BufWriter::with_capacity(WRITE_BUF, file)))
            }
            _ => (None, None),
        };
        self.cur = Some(Entry {
            name,
            dest,
            is_dir,
            part,
            writer,
            resume_size,
            crc: crc32fast::Hasher::new(),
            sha: Sha256::new(),
            written: 0,
            has_descriptor,
            hdr_crc: crc,
            remaining: csize as u64,
            inflater: (method == 8).then(|| Decompress::new(false)),
            inflate_done: false,
        });
        self.state = next;
        Ok(())
    }

    // ---- entry bodies ---------------------------------------------------------------

    fn step_stored(&mut self) -> Result<bool, ExtractError> {
        let mut e = self.cur.take().expect("stored entry in flight");
        let mut from = self.scan;
        while let Some(j) = find_record_sig(&self.pending, from) {
            if let Some((d, crc, cs, us)) = match_descriptor_back(&self.pending, j, e.written) {
                e.write(&self.pending[..j - d])?;
                self.pending.drain(..j);
                self.scan = 0;
                self.finish_entry(e, Some((crc, cs, us)))?;
                self.state = State::Header;
                return Ok(true);
            }
            from = j + 1;
        }
        // No terminator yet: everything but the trailing HOLD bytes is entry data.
        let len = self.pending.len();
        let flush = len.saturating_sub(HOLD);
        if flush > 0 {
            e.write(&self.pending[..flush])?;
            self.pending.drain(..flush);
        }
        self.scan = len.saturating_sub(3).saturating_sub(flush);
        self.cur = Some(e);
        Ok(false)
    }

    fn step_known(&mut self) -> Result<bool, ExtractError> {
        let mut e = self.cur.take().expect("known-size entry in flight");
        let n = e.remaining.min(self.pending.len() as u64) as usize;
        e.write(&self.pending[..n])?;
        self.pending.drain(..n);
        e.remaining -= n as u64;
        if e.remaining == 0 {
            let (crc, size) = (e.hdr_crc, e.written);
            self.finish_entry(e, Some((crc, size, size)))?;
            self.state = State::Header;
            return Ok(true);
        }
        self.cur = Some(e);
        Ok(false)
    }

    fn step_inflate(&mut self) -> Result<bool, ExtractError> {
        let mut e = self.cur.take().expect("deflated entry in flight");
        while !e.inflate_done && !self.pending.is_empty() {
            let ename = &e.name;
            let (status, consumed, produced) = {
                let dec = e.inflater.as_mut().expect("inflater");
                let (bi, bo) = (dec.total_in(), dec.total_out());
                let status = dec
                    .decompress(&self.pending, &mut self.outbuf, FlushDecompress::None)
                    .map_err(|err| {
                        ExtractError::Malformed(format!("deflate error in {ename:?}: {err}"))
                    })?;
                (
                    status,
                    (dec.total_in() - bi) as usize,
                    (dec.total_out() - bo) as usize,
                )
            };
            e.write(&self.outbuf[..produced])?;
            self.pending.drain(..consumed);
            if status == Status::StreamEnd {
                e.inflate_done = true;
            } else if consumed == 0 && produced == 0 {
                break;
            }
        }
        if !e.inflate_done {
            self.cur = Some(e);
            return Ok(false);
        }
        if e.has_descriptor {
            let comp = e.inflater.as_ref().expect("inflater").total_in();
            match parse_descriptor_forward(&self.pending) {
                Forward::NeedMore => {
                    self.cur = Some(e);
                    return Ok(false);
                }
                Forward::Bad => {
                    return Err(ExtractError::Malformed(format!(
                        "no data descriptor after deflated entry {:?}",
                        e.name
                    )))
                }
                Forward::Found { len, crc, cs, us } => {
                    if cs != comp || us != e.written {
                        return Err(ExtractError::Malformed(format!(
                            "data descriptor of {:?} disagrees with the stream \
                             (compressed {cs} vs {comp}, size {us} vs {})",
                            e.name, e.written
                        )));
                    }
                    self.pending.drain(..len);
                    self.finish_entry(e, Some((crc, cs, us)))?;
                }
            }
        } else {
            self.finish_entry(e, None)?;
        }
        self.state = State::Header;
        Ok(true)
    }

    // ---- entry completion -----------------------------------------------------------

    /// `desc` is the `(crc, compressed, uncompressed)` the archive claims; `None` means the
    /// local header already carried them.
    fn finish_entry(
        &mut self,
        mut e: Entry,
        desc: Option<(u32, u64, u64)>,
    ) -> Result<(), ExtractError> {
        let (want_crc, _, want_size) = desc.unwrap_or((e.hdr_crc, e.written, e.written));
        let name = e.name.clone();
        self.locals.push(Record {
            name: name.clone(),
            crc: want_crc,
            size: want_size,
        });

        if e.is_dir {
            if let Some(dir) = &e.dest {
                fs::create_dir_all(dir)?;
            }
            let dest = e.dest.clone();
            self.emit(&name, dest, 0, EntryOutcome::Directory);
            return Ok(());
        }
        self.report.archive_entries += 1;
        let size = e.written;

        if e.dest.is_none() {
            self.report.skipped_unsafe.push(name.clone());
            self.emit(&name, None, size, EntryOutcome::SkippedUnsafe);
            return Ok(());
        }
        if let Some(mut w) = e.writer.take() {
            w.flush()?;
        }
        if e.crc.clone().finalize() != want_crc {
            self.report.crc_failed.push(name.clone());
            self.emit(&name, None, size, EntryOutcome::CrcFailed);
            return Ok(());
        }
        if e.resume_size.is_some() {
            return self.keep_existing(e, want_size, &name, size);
        }
        self.place(&mut e)
    }

    /// A skipped-by-resume entry: its bytes were read and CRC-checked but never written.
    /// Keep the file on disk when the archive agrees with the size we trusted; when it
    /// disagrees, report the entry as failed rather than vouch for a file we cannot rewrite.
    fn keep_existing(
        &mut self,
        e: Entry,
        want_size: u64,
        name: &str,
        size: u64,
    ) -> Result<(), ExtractError> {
        let expected = e.resume_size.unwrap_or(size);
        let Some(dest) = e.dest.clone() else {
            return Ok(());
        };
        if want_size != expected {
            self.report.crc_failed.push(name.to_string());
            self.emit(name, None, size, EntryOutcome::CrcFailed);
            return Ok(());
        }
        let norm = normalize_name(name);
        let hash: [u8; 32] = e.sha.clone().finalize().into();
        match self.seen.get(&norm).cloned() {
            // A duplicate of a name already counted this pass: same bytes → dedupe, as `place`
            // would have; different bytes → nothing left to write, so report it for refetch.
            Some(prev) if prev.hash == hash => {
                self.report.deduped += 1;
                self.emit(name, None, size, EntryOutcome::Deduped);
                Ok(())
            }
            Some(_) => {
                self.report.crc_failed.push(name.to_string());
                self.emit(name, None, size, EntryOutcome::CrcFailed);
                Ok(())
            }
            None => {
                self.seen.insert(
                    norm.clone(),
                    Seen {
                        hash,
                        name: name.to_string(),
                        dest: dest.clone(),
                    },
                );
                self.placed.insert(norm, size);
                self.report.unchanged += 1;
                self.report.bytes += size;
                self.emit(name, Some(dest), size, EntryOutcome::Unchanged);
                Ok(())
            }
        }
    }

    /// Dedupe rules shared with `extract_zip`: byte-identical same-name / whitespace-variant
    /// entries collapse (keeping the cleaner name); differing content under one name is kept
    /// as `name (1).ext`.
    fn place(&mut self, e: &mut Entry) -> Result<(), ExtractError> {
        let dest = e.dest.clone().expect("safe destination");
        let norm = normalize_name(&e.name);
        let hash: [u8; 32] = e.sha.clone().finalize().into();
        let size = e.written;

        if let Some(prev) = self.seen.get(&norm).cloned() {
            if prev.hash == hash {
                self.report.deduped += 1;
                if ws_count(&e.name) < ws_count(&prev.name) && dest != prev.dest && !dest.exists() {
                    fs::rename(&prev.dest, &dest)?;
                    if let Some(s) = self.seen.get_mut(&norm) {
                        s.dest = dest;
                        s.name = e.name.clone();
                    }
                }
                self.emit(&e.name, None, size, EntryOutcome::Deduped);
                return Ok(());
            }
            let disamb = disambiguate(&prev.dest);
            fs::rename(e.part.take().expect("part file"), &disamb)?;
            self.report.renamed += 1;
            self.report.bytes += size;
            self.placed.insert(norm.clone(), size);
            self.emit(&e.name, Some(disamb), size, EntryOutcome::Renamed);
            return Ok(());
        }

        fs::rename(e.part.take().expect("part file"), &dest)?;
        self.seen.insert(
            norm.clone(),
            Seen {
                hash,
                name: e.name.clone(),
                dest: dest.clone(),
            },
        );
        self.report.extracted += 1;
        self.report.bytes += size;
        self.placed.insert(norm, size);
        self.emit(&e.name, Some(dest), size, EntryOutcome::Extracted);
        Ok(())
    }

    // ---- central directory ----------------------------------------------------------

    fn step_central_dir(&mut self) -> Result<bool, ExtractError> {
        if self.pending.len() < 4 {
            return Ok(false);
        }
        let sig: [u8; 4] = self.pending[..4].try_into().expect("4 bytes");
        let p = &self.pending;
        if &sig == SIG_CD {
            if p.len() < 46 {
                return Ok(false);
            }
            let fnlen = u16le(p, 28) as usize;
            let exlen = u16le(p, 30) as usize;
            let cmlen = u16le(p, 32) as usize;
            let total = 46 + fnlen + exlen + cmlen;
            if p.len() < total {
                return Ok(false);
            }
            self.cd.push(Record {
                name: String::from_utf8_lossy(&p[46..46 + fnlen]).into_owned(),
                crc: u32le(p, 16),
                size: u32le(p, 24) as u64,
            });
            self.pending.drain(..total);
            Ok(true)
        } else if &sig == SIG_Z64_EOCD {
            if p.len() < 12 {
                return Ok(false);
            }
            let total = 12usize.saturating_add(u64le(p, 4) as usize);
            if p.len() < total {
                return Ok(false);
            }
            self.pending.drain(..total);
            Ok(true)
        } else if &sig == SIG_Z64_LOC {
            if p.len() < 20 {
                return Ok(false);
            }
            self.pending.drain(..20);
            Ok(true)
        } else if &sig == SIG_EOCD {
            if p.len() < 22 {
                return Ok(false);
            }
            let total = 22 + u16le(p, 20) as usize;
            if p.len() < total {
                return Ok(false);
            }
            self.eocd_total = Some(u16le(p, 10));
            self.pending.clear();
            self.report.central_directory_ok = self.central_directory_agrees();
            self.state = State::Done;
            Ok(true)
        } else {
            Err(ExtractError::Malformed(format!(
                "unexpected record signature {sig:02x?} in the central directory"
            )))
        }
    }

    fn central_directory_agrees(&self) -> bool {
        let counts = self.cd.len() == self.locals.len()
            && self
                .eocd_total
                .is_none_or(|t| t == u16::MAX || t as usize == self.cd.len());
        counts
            && self.cd.iter().zip(&self.locals).all(|(c, l)| {
                c.name == l.name
                    && c.crc == l.crc
                    && (c.size == u32::MAX as u64 || c.size == l.size)
            })
    }
}

// ---- live download + extraction -----------------------------------------------------

/// Failure of a streamed fetch-and-extract run ([`extract_zip_stream`]).
#[derive(Debug, thiserror::Error)]
pub enum ZipStreamError {
    /// The download failed (network, HTTP, API). Entries already placed are kept.
    #[error(transparent)]
    Fetch(#[from] FetchError),
    /// The archive stream was malformed, unsupported, or cut short.
    #[error(transparent)]
    Extract(#[from] ExtractError),
}

/// Download the server zip and extract it as the bytes arrive — no temp archive.
///
/// The async fetch loop hands chunks through a bounded channel to a blocking
/// [`StreamExtractor`] task, so blocking file I/O stays off the runtime and
/// backpressure keeps memory at a few chunks whatever the archive size.
/// `on_entry` fires from that task as each entry completes; `on_bytes(delta)` reports raw
/// archive bytes received (negative rewinds a front-end's counter when a pass restarts).
///
/// A dropped stream **restarts**, up to [`FetchOptions::zip_retries`](crate::fetch::FetchOptions)
/// times, and the restarted pass indexes what the dead pass placed so those entries are
/// received without being rewritten. Malformed / unsupported archives and local I/O errors
/// return at once — another attempt cannot fix them. The archive endpoint ignores `Range`,
/// so a restart re-downloads from byte 0: it buys a completed tree and idle disk, not
/// bandwidth.
pub async fn extract_zip_stream(
    fetcher: &Fetcher,
    meta: &TransferMeta,
    out_dir: &Path,
    on_entry: Box<dyn FnMut(&EntryEvent) + Send>,
    on_bytes: impl Fn(i64) + Send + Sync,
) -> Result<ExtractReport, ZipStreamError> {
    extract_zip_stream_with(
        fetcher,
        meta,
        out_dir,
        on_entry,
        on_bytes,
        ResumeIndex::new(),
    )
    .await
}

/// As [`extract_zip_stream`], plus an initial [`ResumeIndex`]: entries a *previous run*
/// left on disk (build the index from the transfer's file list) are skipped by the very
/// first pass, which is what makes `--skip-existing` work for streamed extraction.
pub async fn extract_zip_stream_with(
    fetcher: &Fetcher,
    meta: &TransferMeta,
    out_dir: &Path,
    on_entry: Box<dyn FnMut(&EntryEvent) + Send>,
    on_bytes: impl Fn(i64) + Send + Sync,
    resume: ResumeIndex,
) -> Result<ExtractReport, ZipStreamError> {
    let restarts = fetcher.zip_restarts();
    let on_entry = Arc::new(Mutex::new(on_entry));
    let on_bytes = Arc::new(on_bytes);
    let mut resume = resume;
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let received = Arc::new(AtomicI64::new(0));
        let counter = received.clone();
        let forwarded = on_bytes.clone();
        let counted = move |n: i64| {
            counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            forwarded(n);
        };
        let sink = on_entry.clone();
        let events: Box<dyn FnMut(&EntryEvent) + Send> = Box::new(move |ev| {
            let mut guard = sink.lock().unwrap_or_else(|p| p.into_inner());
            guard(ev);
        });
        let (result, placed) =
            run_stream_pass(fetcher, meta, out_dir, events, counted, &resume).await;
        match result {
            Ok(report) => return Ok(report),
            Err(err) => {
                // What the dead pass placed (or skipped) is still valid: carry it forward.
                resume.merge(placed);
                if attempt > restarts || !restartable(&err) {
                    return Err(err);
                }
                let seen = received.load(std::sync::atomic::Ordering::Relaxed);
                if seen > 0 {
                    on_bytes(-seen);
                }
                tracing::warn!(
                    "zip stream failed on attempt {attempt}/{}: {err}; restarting with {} entries already on disk",
                    restarts + 1,
                    resume.len()
                );
            }
        }
    }
}

/// Only a stream that stopped early deserves another try: a bad archive or a local I/O
/// error reproduces itself, and a multi-GB download spent on it would be pure loss.
fn restartable(err: &ZipStreamError) -> bool {
    match err {
        ZipStreamError::Fetch(_) => true,
        ZipStreamError::Extract(ExtractError::Truncated(_)) => true,
        ZipStreamError::Extract(_) => false,
    }
}

/// One download + extract pass, returning its outcome with the entries it left on disk
/// (`normalized name -> size`) so those survive a failure and the next pass skips them.
async fn run_stream_pass(
    fetcher: &Fetcher,
    meta: &TransferMeta,
    out_dir: &Path,
    on_entry: Box<dyn FnMut(&EntryEvent) + Send>,
    on_bytes: impl Fn(i64) + Send + Sync,
    resume: &ResumeIndex,
) -> (Result<ExtractReport, ZipStreamError>, HashMap<String, u64>) {
    let (tx, mut rx) = mpsc::channel::<Bytes>(4);
    let out = out_dir.to_path_buf();
    let resume = resume.clone();
    let extractor = tokio::task::spawn_blocking(
        move || -> (Result<ExtractReport, ExtractError>, HashMap<String, u64>) {
            let mut ex = match StreamExtractor::with_resume(&out, on_entry, resume) {
                Ok(ex) => ex,
                Err(e) => return (Err(e), HashMap::new()),
            };
            while let Some(chunk) = rx.blocking_recv() {
                if let Err(e) = ex.feed(&chunk) {
                    return (Err(e), ex.placed().clone());
                }
            }
            let placed = ex.placed().clone();
            (ex.finish(), placed)
        },
    );

    let fetched = fetcher
        .fetch_zip_chunks(meta, |chunk| {
            on_bytes(chunk.len() as i64);
            let tx = tx.clone();
            // A failed send means the extractor died; stop fetching, its error wins below.
            async move { tx.send(chunk).await.is_ok() }
        })
        .await;
    drop(tx); // let the extractor drain what is buffered, then finish
    let (extracted, placed) = match extractor.await {
        Ok(pair) => pair,
        Err(join) => {
            let e = ExtractError::Io(io::Error::other(format!("extract task failed: {join}")));
            return (Err(e.into()), HashMap::new());
        }
    };

    let result = match (fetched, extracted) {
        // The download failed; the extractor's `Truncated` is a symptom, not the cause.
        (Err(e), _) => Err(e.into()),
        (_, Err(e)) => Err(e.into()),
        (_, Ok(report)) => Ok(report),
    };
    (result, placed)
}

// ---- byte-level helpers ---------------------------------------------------------------

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().expect("2 bytes"))
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// A signature that can follow an entry: the next local header or the central directory.
fn is_record_sig(b: &[u8]) -> bool {
    b.len() >= 4
        && b[0] == b'P'
        && b[1] == b'K'
        && matches!((b[2], b[3]), (3, 4) | (1, 2) | (5, 6) | (6, 6))
}

/// First record signature at or after `from` that lies fully inside `buf`.
fn find_record_sig(buf: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 4 <= buf.len() {
        let j = i + buf[i..buf.len() - 3].iter().position(|&b| b == b'P')?;
        if is_record_sig(&buf[j..]) {
            return Some(j);
        }
        i = j + 1;
    }
    None
}

/// Is the record signature at `j` preceded by the data descriptor of a stored entry that has
/// had `written` bytes flushed plus the `pending` ones before the descriptor? Both sizes must
/// equal that byte count. Returns `(descriptor_len, crc, compressed, uncompressed)`.
fn match_descriptor_back(buf: &[u8], j: usize, written: u64) -> Option<(usize, u32, u64, u64)> {
    if j >= 12 {
        let d = if j >= 16 && &buf[j - 16..j - 12] == SIG_DESC {
            16
        } else {
            12
        };
        let n = written + (j - d) as u64;
        let (cs, us) = (u32le(buf, j - 8) as u64, u32le(buf, j - 4) as u64);
        if cs == n && us == n {
            return Some((d, u32le(buf, j - 12), cs, us));
        }
    }
    if j >= 20 {
        let d = if j >= 24 && &buf[j - 24..j - 20] == SIG_DESC {
            24
        } else {
            20
        };
        let n = written + (j - d) as u64;
        let (cs, us) = (u64le(buf, j - 16), u64le(buf, j - 8));
        if cs == n && us == n {
            return Some((d, u32le(buf, j - 20), cs, us));
        }
    }
    None
}

enum Forward {
    NeedMore,
    Bad,
    Found {
        len: usize,
        crc: u32,
        cs: u64,
        us: u64,
    },
}

/// Data descriptor starting at the front of `buf` (after a self-terminating deflate stream),
/// 32-bit or zip64, signature optional; it must be followed by a record signature.
fn parse_descriptor_forward(buf: &[u8]) -> Forward {
    // Longest candidate: sig + crc + 2 * u64 + next signature.
    if buf.len() < 28 {
        return Forward::NeedMore;
    }
    let q = if &buf[..4] == SIG_DESC { 4 } else { 0 };
    if is_record_sig(&buf[q + 12..]) {
        return Forward::Found {
            len: q + 12,
            crc: u32le(buf, q),
            cs: u32le(buf, q + 4) as u64,
            us: u32le(buf, q + 8) as u64,
        };
    }
    if is_record_sig(&buf[q + 20..]) {
        return Forward::Found {
            len: q + 20,
            crc: u32le(buf, q),
            cs: u64le(buf, q + 4),
            us: u64le(buf, q + 12),
        };
    }
    Forward::Bad
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::api::ApiClient;
    use crate::fetch::FetchOptions;

    struct T {
        name: &'static str,
        data: Vec<u8>,
        deflate: bool,
        desc_sig: bool,
        bad_crc: bool,
    }

    fn t(name: &'static str, data: &[u8]) -> T {
        T {
            name,
            data: data.to_vec(),
            deflate: false,
            desc_sig: true,
            bad_crc: false,
        }
    }

    fn deflate(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    /// An archive shaped like the server's: flags 0x0808, zero sizes in the local headers,
    /// descriptors after the data, central directory at the end.
    fn archive(entries: &[T]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for e in entries {
            let (comp, method) = if e.deflate {
                (deflate(&e.data), 8u16)
            } else {
                (e.data.clone(), 0u16)
            };
            let crc = crc32fast::hash(&e.data) ^ u32::from(e.bad_crc);
            let offset = out.len() as u32;
            out.extend_from_slice(SIG_LOCAL);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0808u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]); // time + date
            out.extend_from_slice(&[0; 12]); // crc, csize, usize
            out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(e.name.as_bytes());
            out.extend_from_slice(&comp);
            if e.desc_sig {
                out.extend_from_slice(SIG_DESC);
            }
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());

            cd.extend_from_slice(SIG_CD);
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0x0808u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&[0; 4]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 8]); // extra, comment, disk, internal attrs
            cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(e.name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(SIG_EOCD);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    type Events = Arc<Mutex<Vec<(String, EntryOutcome)>>>;

    fn run(
        bytes: &[u8],
        chunk: usize,
    ) -> (
        tempfile::TempDir,
        Result<ExtractReport, ExtractError>,
        Events,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let events: Events = Arc::default();
        let sink = events.clone();
        let mut ex = StreamExtractor::new(
            dir.path(),
            Box::new(move |ev| sink.lock().unwrap().push((ev.name.clone(), ev.outcome))),
        )
        .unwrap();
        let mut result = Ok(());
        for c in bytes.chunks(chunk.max(1)) {
            result = ex.feed(c);
            if result.is_err() {
                break;
            }
        }
        let report = result.and_then(|()| ex.finish());
        (dir, report, events)
    }

    fn listed(path: &str, size: u64) -> crate::api::FileEntry {
        crate::api::FileEntry {
            path: path.into(),
            name: String::new(),
            size,
            prefix: String::new(),
            key: "k".into(),
            downloadable: true,
            group: CODE.into(),
        }
    }

    fn leftovers_at(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".rakuten-part")
                {
                    out.push(p);
                }
            }
        }
        out
    }

    fn read(dir: &tempfile::TempDir, rel: &str) -> Vec<u8> {
        fs::read(dir.path().join(rel)).unwrap()
    }

    fn leftovers(dir: &tempfile::TempDir) -> Vec<PathBuf> {
        fn walk(p: &Path, out: &mut Vec<PathBuf>) {
            for e in fs::read_dir(p).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".rakuten-part")
                {
                    out.push(path);
                }
            }
        }
        let mut v = Vec::new();
        walk(dir.path(), &mut v);
        v
    }

    #[test]
    fn extracts_stored_entries_with_descriptors_at_any_chunking() {
        let zip = archive(&[
            t("a.jpg", b"hello"),
            t("sub/b.jpg", b"world!"),
            t("empty.txt", b""),
        ]);
        for chunk in [1, 2, 7, 33, 4096, zip.len()] {
            let (dir, report, _) = run(&zip, chunk);
            let r = report.unwrap_or_else(|e| panic!("chunk {chunk}: {e}"));
            assert_eq!(
                (r.extracted, r.deduped, r.renamed),
                (3, 0, 0),
                "chunk {chunk}"
            );
            assert_eq!(r.bytes, 11);
            assert_eq!(r.archive_entries, 3);
            assert!(r.central_directory_ok);
            assert_eq!(read(&dir, "a.jpg"), b"hello");
            assert_eq!(read(&dir, "sub/b.jpg"), b"world!");
            assert_eq!(read(&dir, "empty.txt"), b"");
            assert!(leftovers(&dir).is_empty());
        }
    }

    #[test]
    fn entries_land_before_the_archive_ends() {
        let zip = archive(&[t("one.bin", b"first"), t("two.bin", b"second")]);
        let dir = tempfile::tempdir().unwrap();
        let mut ex = StreamExtractor::new(dir.path(), Box::new(|_| {})).unwrap();
        // Up to just past the first descriptor and the second local header.
        let cut = zip.windows(4).position(|w| w == SIG_LOCAL).unwrap();
        let second = zip[cut + 4..]
            .windows(4)
            .position(|w| w == SIG_LOCAL)
            .unwrap()
            + cut
            + 4;
        ex.feed(&zip[..second + 4]).unwrap();
        assert_eq!(fs::read(dir.path().join("one.bin")).unwrap(), b"first");
        assert!(!dir.path().join("two.bin").exists());
        ex.feed(&zip[second + 4..]).unwrap();
        assert!(ex.finish().unwrap().central_directory_ok);
    }

    #[test]
    fn payload_that_looks_like_zip_records_is_not_mistaken_for_framing() {
        let mut nasty = b"PK\x03\x04 not a header ".to_vec();
        nasty.extend_from_slice(SIG_DESC);
        nasty.extend_from_slice(&[0u8; 12]);
        nasty.extend_from_slice(SIG_CD);
        nasty.extend_from_slice(b" tail");
        let zip = archive(&[t("tricky.bin", &nasty), t("after.txt", b"ok")]);
        for chunk in [1, 5, zip.len()] {
            let (dir, report, _) = run(&zip, chunk);
            let r = report.unwrap();
            assert_eq!(r.extracted, 2);
            assert!(r.central_directory_ok);
            assert_eq!(read(&dir, "tricky.bin"), nasty);
            assert_eq!(read(&dir, "after.txt"), b"ok");
        }
    }

    #[test]
    fn descriptor_without_signature_is_understood() {
        let mut a = t("a.txt", b"abc");
        a.desc_sig = false;
        let mut b = t("b.txt", b"defg");
        b.desc_sig = false;
        let (dir, report, _) = run(&archive(&[a, b]), 3);
        let r = report.unwrap();
        assert_eq!(r.extracted, 2);
        assert_eq!(read(&dir, "b.txt"), b"defg");
    }

    #[test]
    fn deflated_entries_with_descriptors() {
        let text = "the quick brown fox ".repeat(500);
        let mut d = t("fox.txt", text.as_bytes());
        d.deflate = true;
        let zip = archive(&[d, t("plain.txt", b"plain")]);
        for chunk in [1, 13, zip.len()] {
            let (dir, report, _) = run(&zip, chunk);
            let r = report.unwrap_or_else(|e| panic!("chunk {chunk}: {e}"));
            assert_eq!(r.extracted, 2);
            assert!(r.central_directory_ok);
            assert_eq!(read(&dir, "fox.txt"), text.as_bytes());
            assert_eq!(read(&dir, "plain.txt"), b"plain");
        }
    }

    #[test]
    fn dedupes_whitespace_variants_and_keeps_collisions() {
        let zip = archive(&[
            t("a .jpg", b"same"),
            t("a.jpg", b"same"),
            t("b.jpg", b"one"),
            t("b .jpg", b"two"),
            t("c.jpg", b"solo"),
        ]);
        let (dir, report, events) = run(&zip, 11);
        let r = report.unwrap();
        assert_eq!((r.extracted, r.deduped, r.renamed), (3, 1, 1));
        assert_eq!(r.archive_entries, 5);
        assert_eq!(r.unique_files(), 4);
        assert_eq!(r.bytes, 4 + 3 + 3 + 4);
        // Kept under the cleaner name.
        assert_eq!(read(&dir, "a.jpg"), b"same");
        assert!(!dir.path().join("a .jpg").exists());
        assert_eq!(read(&dir, "b.jpg"), b"one");
        assert_eq!(read(&dir, "b (1).jpg"), b"two");
        assert_eq!(read(&dir, "c.jpg"), b"solo");
        assert!(leftovers(&dir).is_empty());
        let outcomes: Vec<EntryOutcome> = events.lock().unwrap().iter().map(|e| e.1).collect();
        assert_eq!(
            outcomes,
            [
                EntryOutcome::Extracted,
                EntryOutcome::Deduped,
                EntryOutcome::Extracted,
                EntryOutcome::Renamed,
                EntryOutcome::Extracted,
            ]
        );
    }

    #[test]
    fn crc_mismatch_is_reported_and_the_rest_still_extracts() {
        let mut bad = t("bad.bin", b"corrupt me");
        bad.bad_crc = true;
        let (dir, report, _) = run(&archive(&[t("ok1.txt", b"1"), bad, t("ok2.txt", b"2")]), 9);
        let r = report.unwrap();
        assert_eq!(r.crc_failed, ["bad.bin"]);
        assert_eq!(r.extracted, 2);
        assert!(!dir.path().join("bad.bin").exists());
        assert!(leftovers(&dir).is_empty());
        assert_eq!(read(&dir, "ok2.txt"), b"2");
        assert!(
            r.central_directory_ok,
            "the CD carries the same (wrong) descriptor CRC"
        );
    }

    #[test]
    fn zip_slip_entries_are_skipped() {
        let (dir, report, _) = run(&archive(&[t("../evil.txt", b"x"), t("fine.txt", b"y")]), 6);
        let r = report.unwrap();
        assert_eq!(r.skipped_unsafe, ["../evil.txt"]);
        assert_eq!(r.extracted, 1);
        assert!(!dir.path().parent().unwrap().join("evil.txt").exists());
        assert_eq!(read(&dir, "fine.txt"), b"y");
    }

    #[test]
    fn truncated_stream_is_an_error_and_leaves_no_part_files() {
        let zip = archive(&[t("big.bin", &[7u8; 5000]), t("two.bin", &[8u8; 5000])]);
        for cut in [20, 2500, 5100, zip.len() - 30, zip.len() - 1] {
            let (dir, report, _) = run(&zip[..cut], 1000);
            assert!(
                matches!(report, Err(ExtractError::Truncated(_))),
                "cut at {cut}: {report:?}"
            );
            assert!(leftovers(&dir).is_empty(), "cut at {cut}");
        }
    }

    #[test]
    fn central_directory_disagreement_is_flagged() {
        let mut zip = archive(&[t("a.txt", b"aaa"), t("b.txt", b"bbb")]);
        // Flip a CRC byte inside the first central-directory record.
        let cd = zip.windows(4).position(|w| w == SIG_CD).unwrap();
        zip[cd + 16] ^= 0xFF;
        let (_, report, _) = run(&zip, 50);
        let r = report.unwrap();
        assert_eq!(r.extracted, 2);
        assert!(!r.central_directory_ok);
    }

    #[test]
    fn unsupported_compression_is_explicit() {
        let mut zip = archive(&[t("a.txt", b"aaa")]);
        zip[8] = 12; // bzip2
        let (_, report, _) = run(&zip, 100);
        assert!(
            matches!(report, Err(ExtractError::Unsupported(_))),
            "{report:?}"
        );
    }

    // ---- live download + extraction ----

    const CODE: &str = "TESTCODE123";

    fn meta_for(server_uri: &str) -> TransferMeta {
        TransferMeta {
            code: CODE.into(),
            transfer_id: "tid".into(),
            server: server_uri.into(),
            file_count: 2,
            file_size: 11,
            expires_at: 4_102_444_800,
            has_password: false,
            summary: None,
        }
    }

    /// Mount the minting chain (`key/search` → `download/web`) and a GET /zip
    /// serving `body` with `status`.
    async fn mount_zip(server: &MockServer, status: u16, body: Vec<u8>) {
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/search/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/download/web")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "url": format!("{}/zip", server.uri()) })),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(status).set_body_bytes(body))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mount only the minting chain (`key/search` -> `download/web`), so a test can
    /// answer `GET /zip` differently per pass (restart).
    async fn mount_mint(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path(format!("/transfer/v1/key/search/{CODE}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/link/{CODE}/download/web")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "url": format!("{}/zip", server.uri()) })),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn extract_zip_stream_unzips_as_it_downloads() {
        let server = MockServer::start().await;
        let zip = archive(&[t("a.jpg", b"hello"), t("sub/b.jpg", b"world!")]);
        mount_zip(&server, 200, zip.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions::default(),
        );
        let events: Events = Arc::default();
        let sink = events.clone();
        let bytes = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let counter = bytes.clone();
        let report = extract_zip_stream(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(move |ev| sink.lock().unwrap().push((ev.name.clone(), ev.outcome))),
            move |n| {
                counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            },
        )
        .await
        .unwrap();
        assert_eq!(
            (report.extracted, report.deduped, report.renamed),
            (2, 0, 0)
        );
        assert!(report.central_directory_ok);
        assert_eq!(
            bytes.load(std::sync::atomic::Ordering::Relaxed),
            zip.len() as i64
        );
        assert_eq!(read(&dir, "a.jpg"), b"hello");
        assert_eq!(read(&dir, "sub/b.jpg"), b"world!");
        assert!(leftovers(&dir).is_empty());
        assert_eq!(events.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn extract_zip_stream_cut_keeps_finished_files() {
        let server = MockServer::start().await;
        let zip = archive(&[t("one.bin", b"first"), t("two.bin", &[9u8; 5000])]);
        // Cut inside the second entry: the first is complete, the second is not.
        let first = zip.windows(4).position(|w| w == SIG_LOCAL).unwrap();
        let second = zip[first + 4..]
            .windows(4)
            .position(|w| w == SIG_LOCAL)
            .unwrap()
            + first
            + 4;
        mount_zip(&server, 200, zip[..second + 104].to_vec()).await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                zip_retries: 0,
                ..Default::default()
            },
        );
        let err = extract_zip_stream(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(|_| {}),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ZipStreamError::Extract(ExtractError::Truncated(_))),
            "{err:?}"
        );
        assert_eq!(read(&dir, "one.bin"), b"first");
        assert!(!dir.path().join("two.bin").exists());
        assert!(leftovers(&dir).is_empty());
    }

    #[tokio::test]
    async fn extract_zip_stream_http_error_is_a_fetch_error() {
        let server = MockServer::start().await;
        mount_zip(&server, 500, Vec::new()).await;
        let dir = tempfile::tempdir().unwrap();
        // `zip_retries: 0`: the streaming path tries exactly once (mount_zip expect(1)).
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                zip_retries: 0,
                ..Default::default()
            },
        );
        let err = extract_zip_stream(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(|_| {}),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, ZipStreamError::Fetch(FetchError::HttpStatus(500))),
            "{err:?}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn extract_zip_stream_restarts_a_dropped_download() {
        let server = MockServer::start().await;
        let zip = archive(&[t("a.jpg", b"hello"), t("sub/b.jpg", b"world!")]);
        // A dropped stream (HTTP 500 mid-download) then the full archive.
        mount_mint(&server).await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip.clone()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                zip_retries: 1,
                ..Default::default()
            },
        );
        let events: Events = Arc::default();
        let sink = events.clone();
        let report = extract_zip_stream(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(move |ev| sink.lock().unwrap().push((ev.name.clone(), ev.outcome))),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            (report.extracted, report.deduped, report.unchanged),
            (2, 0, 0),
            "{report:?}"
        );
        assert_eq!(read(&dir, "a.jpg"), b"hello");
        assert_eq!(read(&dir, "sub/b.jpg"), b"world!");
        assert!(leftovers(&dir).is_empty());
        // The first pass died before any entry completed, so nothing was skipped.
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .all(|(_, o)| *o == EntryOutcome::Extracted),
            "{:?}",
            events.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn extract_zip_stream_restarts_without_rewriting_placed_files() {
        let server = MockServer::start().await;
        let zip = archive(&[t("one.bin", b"first"), t("two.bin", &[9u8; 4096])]);
        mount_mint(&server).await;
        // Pass 1 delivers `one.bin` and then the connection drops; pass 2 is complete and
        // must not rewrite the file pass 1 already placed.
        let cut = {
            let first = zip.windows(4).position(|w| w == SIG_LOCAL).unwrap();
            let second = zip[first + 4..]
                .windows(4)
                .position(|w| w == SIG_LOCAL)
                .unwrap()
                + first
                + 4;
            zip[..second + 40].to_vec()
        };
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(cut))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zip"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(zip.clone()))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions {
                zip_retries: 1,
                ..Default::default()
            },
        );
        let events: Events = Arc::default();
        let sink = events.clone();
        let streamed = Arc::new(std::sync::atomic::AtomicI64::new(0));
        let counter = streamed.clone();
        let report = extract_zip_stream(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(move |ev| sink.lock().unwrap().push((ev.name.clone(), ev.outcome))),
            move |n| {
                counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            },
        )
        .await
        .unwrap();
        // Pass 1's dead bytes were rewound, so the counter ends at one archive's worth.
        assert_eq!(
            streamed.load(std::sync::atomic::Ordering::Relaxed),
            zip.len() as i64,
            "a restart must rewind the caller's byte counter"
        );
        assert!(report.central_directory_ok, "{report:?}");
        assert_eq!(report.unique_files(), 2, "{report:?}");
        assert_eq!(report.unchanged, 1, "{report:?}");
        assert_eq!(report.bytes, 5 + 4096, "skipped bytes still count");
        let seen = events.lock().unwrap().clone();
        assert!(
            seen.contains(&("one.bin".to_string(), EntryOutcome::Extracted)),
            "{seen:?}"
        );
        assert!(
            seen.contains(&("one.bin".to_string(), EntryOutcome::Unchanged)),
            "{seen:?}"
        );
        assert!(leftovers(&dir).is_empty());
    }

    #[test]
    fn resume_counts_a_skipped_duplicate_only_once() {
        // The server zip repeats byte-identical entries; when the name is already on disk
        // the first becomes `unchanged` and the copy must still dedupe, not double-count.
        let zip = archive(&[
            t("a.jpg", b"hello"),
            t("a.jpg", b"hello"),
            t("b.jpg", b"world"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.jpg"), b"hello").unwrap();
        let resume = ResumeIndex::from_files(&[listed("a.jpg", 5), listed("b.jpg", 5)]);
        let mut ex = StreamExtractor::with_resume(dir.path(), Box::new(|_| {}), resume).unwrap();
        ex.feed(&zip).unwrap();
        let placed = ex.placed().clone();
        let r = ex.finish().unwrap();
        assert_eq!(
            (r.extracted, r.unchanged, r.deduped, r.renamed),
            (1, 1, 1, 0),
            "{r:?}"
        );
        assert_eq!(r.unique_files(), 2, "{r:?}");
        assert_eq!(r.bytes, 10, "each unique file counted once");
        // `placed` is what the next pass may skip: the skipped file belongs in it too.
        assert_eq!(placed.len(), 2, "{placed:?}");
        assert!(r.central_directory_ok);
        assert!(leftovers_at(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn resume_index_keeps_an_existing_file_and_writes_the_rest() {
        let server = MockServer::start().await;
        let zip = archive(&[t("a.jpg", b"hello"), t("sub/b.jpg", b"world!")]);
        mount_zip(&server, 200, zip.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        // Same size, different content: the index trusts the size (as `skip_existing` does),
        // so the file is kept untouched and reported unchanged.
        fs::write(dir.path().join("a.jpg"), b"HELLO").unwrap();
        let files = vec![
            crate::api::FileEntry {
                path: "a.jpg".into(),
                name: String::new(),
                size: 5,
                prefix: String::new(),
                key: "k".into(),
                downloadable: true,
                group: CODE.into(),
            },
            crate::api::FileEntry {
                path: "sub/b.jpg".into(),
                name: String::new(),
                size: 6,
                prefix: String::new(),
                key: "k2".into(),
                downloadable: true,
                group: CODE.into(),
            },
        ];
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions::default(),
        );
        let report = extract_zip_stream_with(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(|_| {}),
            |_| {},
            ResumeIndex::from_files(&files),
        )
        .await
        .unwrap();
        assert_eq!((report.extracted, report.unchanged), (1, 1), "{report:?}");
        assert_eq!(report.unique_files(), 2);
        assert_eq!(read(&dir, "a.jpg"), b"HELLO", "resume must not rewrite");
        assert_eq!(read(&dir, "sub/b.jpg"), b"world!");
        assert!(leftovers(&dir).is_empty());
    }

    #[tokio::test]
    async fn resume_index_rewrites_a_short_file() {
        let server = MockServer::start().await;
        let zip = archive(&[t("a.jpg", b"hello"), t("sub/b.jpg", b"world!")]);
        mount_zip(&server, 200, zip.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.jpg"), b"hel").unwrap(); // truncated by an earlier cut
        let files = vec![
            crate::api::FileEntry {
                path: "a.jpg".into(),
                name: String::new(),
                size: 5,
                prefix: String::new(),
                key: "k".into(),
                downloadable: true,
                group: CODE.into(),
            },
            crate::api::FileEntry {
                path: "sub/b.jpg".into(),
                name: String::new(),
                size: 6,
                prefix: String::new(),
                key: "k2".into(),
                downloadable: true,
                group: CODE.into(),
            },
        ];
        let fetcher = Fetcher::new(
            ApiClient::with_api_base(server.uri()),
            FetchOptions::default(),
        );
        let report = extract_zip_stream_with(
            &fetcher,
            &meta_for(&server.uri()),
            dir.path(),
            Box::new(|_| {}),
            |_| {},
            ResumeIndex::from_files(&files),
        )
        .await
        .unwrap();
        assert_eq!((report.extracted, report.unchanged), (2, 0), "{report:?}");
        assert_eq!(read(&dir, "a.jpg"), b"hello");
    }

    #[test]
    fn resume_index_drops_ambiguous_names() {
        let entry = |path: &str, size: u64| crate::api::FileEntry {
            path: path.into(),
            name: String::new(),
            size,
            prefix: String::new(),
            key: "k".into(),
            downloadable: true,
            group: CODE.into(),
        };
        // Whitespace variants of one name with different sizes cannot be told apart.
        let idx = ResumeIndex::from_files(&[entry("a b.jpg", 5), entry("a  b.jpg", 9)]);
        assert_eq!(idx.len(), 0);
        let idx = ResumeIndex::from_files(&[entry("a b.jpg", 5), entry("a  b.jpg", 5)]);
        assert_eq!(idx.len(), 1);
        assert_eq!(ResumeIndex::from_files(&[entry("a.jpg", 5)]).len(), 1);
        assert!(ResumeIndex::new().is_empty());
    }

    #[test]
    fn non_transport_errors_are_not_restarted() {
        let trunc: ZipStreamError = ExtractError::Truncated("x".into()).into();
        assert!(restartable(&trunc));
        let fetch: ZipStreamError = FetchError::HttpStatus(500).into();
        assert!(restartable(&fetch));
        let bad: ZipStreamError = ExtractError::Malformed("x".into()).into();
        assert!(!restartable(&bad));
        let io: ZipStreamError = ExtractError::Io(io::Error::other("disk full")).into();
        assert!(!restartable(&io));
        let unsupported: ZipStreamError = ExtractError::Unsupported("method 12".into()).into();
        assert!(!restartable(&unsupported));
    }
}
