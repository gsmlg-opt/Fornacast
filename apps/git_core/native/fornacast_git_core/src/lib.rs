use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Cursor, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use gix_object::bstr::ByteSlice;

mod anchored_remove;
mod bounded_blob;
mod git_data;
mod lfs_candidates;

#[cfg(test)]
use lfs_candidates::expand_lfs_scan_object_impl;

#[rustler::nif(schedule = "DirtyIo")]
fn contained_tree_identity(
    storage_root: String,
    relative_segments: Vec<String>,
    deadline_ms: u64,
) -> Result<anchored_remove::IdentityResult, anchored_remove::AnchoredRemoveError> {
    anchored_remove::contained_tree_identity(storage_root, relative_segments, deadline_ms)
}

#[rustler::nif(schedule = "DirtyIo")]
fn remove_contained_tree(
    storage_root: String,
    relative_segments: Vec<String>,
    expected_proof: anchored_remove::ContainedTreeProof,
    deadline_ms: u64,
) -> Result<anchored_remove::RemoveResult, anchored_remove::AnchoredRemoveError> {
    anchored_remove::remove_contained_tree(
        storage_root,
        relative_segments,
        expected_proof,
        deadline_ms,
    )
}

type NativeCommit = (
    String,
    String,
    String,
    (String, String, i64),
    (String, String, i64),
    Vec<String>,
);

type NativeRangeCommit = (NativeCommit, String);
type NativeTreeEntry = (String, String, String, String);
type NativeBlobMetadata = (Vec<u8>, String, u64);
type NativeBlobBody<'env> = (u64, rustler::Binary<'env>, bool, bool);
type NativeLfsChild = (String, String);
type NativeLfsCandidate = (Vec<u8>, u64);
type NativeLfsExpansion = (
    String,
    Vec<NativeLfsChild>,
    Option<NativeLfsCandidate>,
    Option<u64>,
);
type NativeDiffLine = (String, Option<u32>, Option<u32>, Vec<u8>);
type NativeDiffStats = (u64, u64, bool, Vec<NativeDiffLine>);
type NativeDiffFile = (
    Vec<u8>,
    String,
    Option<String>,
    Option<String>,
    bool,
    NativeDiffStats,
);
type NativeCommitDiff = (Vec<NativeDiffFile>, Vec<u8>, bool, u64, u64, u64);
type NativeComparisonDiff = (Vec<NativeDiffFile>, bool, u64, u64, u64);
type NativeSearchResult = (Vec<u8>, Option<u64>, Option<Vec<u8>>);
type NativeSearchResults = (Vec<NativeSearchResult>, u64, u64, Vec<String>);
type NativeLanguageStat = (String, u64);
type NativeRepositoryAnalysis = (Vec<NativeLanguageStat>, u64, u64, u64, bool);
type NativeRef = (Vec<u8>, String, String);
type NativeRefSummary = (usize, usize, Vec<NativeRef>, Vec<NativeRef>, bool);
type NativeTreeCommit = (String, String, String, i64);
type NativeTreeHistoryEntry = (Vec<u8>, String, String, String, NativeTreeCommit);
type NativeReceiveCommand = (String, String, String);
type NativeReceiveStatus = (String, String, String);
type NativeError = (String, String);
type NativeSignature = (Vec<u8>, Vec<u8>, i64, i32);
type NativeMergeAnalysis = ((String, String), String, bool, u64, u64, u64, u64);

struct PackObject {
    kind: gix_object::Kind,
    data: Vec<u8>,
}

struct ReceiveCommand {
    old: String,
    new: String,
    ref_name: String,
}

#[derive(Clone)]
struct ScannedRef {
    name: Vec<u8>,
    kind: &'static str,
    target: String,
}

struct RefSummaryBuilder {
    branch_count: usize,
    tag_count: usize,
    branches: Vec<ScannedRef>,
    tags: Vec<ScannedRef>,
}

struct RouteMatch {
    reference: ScannedRef,
    selector_full_name: Vec<u8>,
    repository_path: Vec<u8>,
}

enum DirectRefTarget {
    Missing,
    Symbolic,
    Object(gix_hash::ObjectId),
}

#[derive(Clone)]
struct CommitNode {
    tree: gix_hash::ObjectId,
    parents: Vec<gix_hash::ObjectId>,
    committer_time: i64,
}

struct DecodedByteBudget {
    seen: BTreeSet<gix_hash::ObjectId>,
    used: u64,
    limit: u64,
}

struct ComparisonCommitBudget {
    seen_commits: BTreeSet<gix_hash::ObjectId>,
    commit_limit: usize,
    decoded: DecodedByteBudget,
}

struct ComparisonDiffBudget {
    validated_trees: BTreeSet<gix_hash::ObjectId>,
    tree_entries: usize,
    tree_entry_limit: usize,
    changed_files: usize,
    file_limit: usize,
    decoded: DecodedByteBudget,
}

impl DecodedByteBudget {
    fn new(limit: u64) -> Self {
        Self {
            seen: BTreeSet::new(),
            used: 0,
            limit: comparison_byte_limit(limit),
        }
    }

    fn charge(
        &mut self,
        oid: gix_hash::ObjectId,
        decoded_size: usize,
        detail: &'static str,
    ) -> Result<(), NativeError> {
        if !self.seen.insert(oid) {
            return Ok(());
        }
        let decoded_size =
            u64::try_from(decoded_size).map_err(|_| native_error("scan_byte_limit", detail))?;
        let next = self
            .used
            .checked_add(decoded_size)
            .ok_or_else(|| native_error("scan_byte_limit", detail))?;
        if next > self.limit {
            return Err(native_error("scan_byte_limit", detail));
        }
        self.used = next;
        Ok(())
    }
}

impl ComparisonCommitBudget {
    fn new(commit_limit: usize, byte_limit: u64) -> Self {
        Self {
            seen_commits: BTreeSet::new(),
            commit_limit: comparison_commit_limit(commit_limit),
            decoded: DecodedByteBudget::new(byte_limit),
        }
    }
}

impl ComparisonDiffBudget {
    fn new(tree_entry_limit: usize, file_limit: usize, byte_limit: u64) -> Self {
        Self {
            validated_trees: BTreeSet::new(),
            tree_entries: 0,
            tree_entry_limit: comparison_tree_entry_limit(tree_entry_limit),
            changed_files: 0,
            file_limit: comparison_file_limit(file_limit),
            decoded: DecodedByteBudget::new(byte_limit),
        }
    }

    fn record_tree_entry(&mut self) -> Result<(), NativeError> {
        self.tree_entries = self.tree_entries.checked_add(1).ok_or_else(|| {
            native_error("tree_entry_limit", "comparison tree-entry count overflow")
        })?;
        if self.tree_entries > self.tree_entry_limit {
            Err(native_error(
                "tree_entry_limit",
                "comparison diff exceeded its tree-entry limit",
            ))
        } else {
            Ok(())
        }
    }

    fn record_changed_file(&mut self) -> Result<(), NativeError> {
        self.changed_files = self.changed_files.checked_add(1).ok_or_else(|| {
            native_error("diff_file_limit", "comparison changed-file count overflow")
        })?;
        if self.changed_files > self.file_limit {
            Err(native_error(
                "diff_file_limit",
                "comparison diff exceeded its changed-file limit",
            ))
        } else {
            Ok(())
        }
    }
}

struct OrderedCommitGraph {
    tip: gix_hash::ObjectId,
    ordered: Vec<gix_hash::ObjectId>,
    nodes: BTreeMap<gix_hash::ObjectId, CommitNode>,
}

#[derive(Debug, PartialEq, Eq)]
struct CommitPageWindow {
    start: usize,
    end: usize,
    total_pages: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct TreePageWindow {
    start: usize,
    end: usize,
}

#[derive(Clone)]
struct DirectTreeEntry {
    name: Vec<u8>,
    kind: &'static str,
    mode: String,
    oid: gix_hash::ObjectId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TreeEntryState {
    mode: u16,
    oid: gix_hash::ObjectId,
    is_tree: bool,
}

#[derive(Clone, Copy)]
enum CommitPosition {
    Tip,
    Ancestor,
}

const REF_SAMPLE_LIMIT: usize = 100;
const REF_PAGE_LIMIT: usize = 100;
const REF_SCAN_DEADLINE: Duration = Duration::from_secs(5);
const COMMIT_SCAN_DEADLINE: Duration = Duration::from_secs(5);
const COMMIT_PAGE_LIMIT: usize = 50;
const TREE_PAGE_LIMIT: usize = 200;
const INLINE_BLOB_LIMIT: usize = 1_048_576;
const COMPLETE_BLOB_LIMIT: u64 = 100_000_000;
const LFS_CANDIDATE_BLOB_LIMIT: u64 = 1024;
const LFS_EXPANSION_CHILD_LIMIT: usize = 200;
const LFS_CANDIDATE_STRUCTURAL_BYTE_LIMIT: u64 = 64 * 1024 * 1024;
const DIFF_SOURCE_LIMIT: usize = 200_000;
const DIFF_FILE_LIMIT: usize = 1_000;
const DIFF_FILE_PAGE_LIMIT: usize = 100;
const DIFF_SCAN_DEADLINE: Duration = Duration::from_secs(5);
const SEARCH_FILE_LIMIT: u64 = 10_000;
const SEARCH_BYTE_LIMIT: u64 = 64 * 1024 * 1024;
const SEARCH_RESULT_LIMIT: usize = 100;
const SEARCH_BLOB_LIMIT: u64 = 1024 * 1024;
const SEARCH_SCAN_DEADLINE: Duration = Duration::from_secs(2);
const SEARCH_SNIPPET_LIMIT: usize = 240;
const ANALYSIS_FILE_LIMIT: u64 = 100_000;
const ANALYSIS_BYTE_LIMIT: u64 = 512 * 1024 * 1024;
const ANALYSIS_SCAN_DEADLINE: Duration = Duration::from_secs(2);
const DISK_USAGE_SCAN_DEADLINE: Duration = Duration::from_secs(2);
const MERGE_COMMIT_LIMIT: usize = 50_000;
const MERGE_TREE_ENTRY_LIMIT: usize = 100_000;
const MERGE_CHANGED_PATH_LIMIT: usize = 10_000;
const MERGE_BLOB_LIMIT: u64 = 8 * 1024 * 1024;
const MERGE_BYTE_LIMIT: u64 = 64 * 1024 * 1024;
const MERGE_OBJECT_ENTRY_OVERHEAD: u64 = 64;
const MERGE_PATH_ENTRY_OVERHEAD: u64 = 128;
const MERGE_DEADLINE: Duration = Duration::from_secs(30);
const MERGE_MESSAGE_LIMIT: usize = 1024 * 1024;
const SIGNATURE_NAME_LIMIT: usize = 255;
const SIGNATURE_EMAIL_LIMIT: usize = 320;
const MERGE_WORKER_STACK_SIZE: usize = 2 * 1024 * 1024;
const MERGE_ANALYSIS_WORKERS: usize = 4;
const MERGE_WRITE_WORKERS: usize = 1;
const COMPARISON_COMMIT_LIMIT: usize = MERGE_COMMIT_LIMIT;
const COMPARISON_TREE_ENTRY_LIMIT: usize = MERGE_TREE_ENTRY_LIMIT;
const COMPARISON_FILE_LIMIT: usize = SEARCH_FILE_LIMIT as usize;
const COMPARISON_BYTE_LIMIT: u64 = MERGE_BYTE_LIMIT;
const REF_UPDATE_DEADLINE: Duration = Duration::from_secs(10);
const CAS_COMMIT_VISIT_LIMIT: usize = 50_000;
static CAS_QUARANTINE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const NO_FINAL_NEWLINE_MARKER: &[u8] = b"\\ No newline at end of file\n";
// This remains independent of object size while leaving room for the complete mandatory tag
// header, including long ref-derived tag names, before an arbitrarily large message body.
const SNAPSHOT_OBJECT_PREFIX_LIMIT: usize = 64 * 1024;

#[cfg(test)]
static TREE_HISTORY_GRAPH_WALKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static MERGE_WORKERS_STARTED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct RetainedDiffSource {
    patch: Vec<u8>,
    limit: usize,
    truncated: bool,
}

struct CasFileLock {
    _guard: std::fs::File,
    _marker: gix::lock::Marker,
}

struct DiffFileMetadata {
    path: Vec<u8>,
    status: &'static str,
    old_oid: Option<gix_hash::ObjectId>,
    new_oid: Option<gix_hash::ObjectId>,
    old_mode: Option<gix_object::tree::EntryMode>,
    new_mode: Option<gix_object::tree::EntryMode>,
}

#[derive(Clone, Copy)]
struct VerifiedDiffResource {
    binary: bool,
    missing_final_newline_at: Option<u32>,
}

struct VerifiedDiffResources {
    old: Option<VerifiedDiffResource>,
    new: Option<VerifiedDiffResource>,
}

#[derive(Clone)]
struct SearchTreeEntry {
    name: Vec<u8>,
    mode: u16,
    oid: gix_hash::ObjectId,
}

struct SearchTreeFrame {
    prefix: Vec<u8>,
    data: Vec<u8>,
    hash_kind: gix_hash::Kind,
    offset: usize,
    previous: Option<(Vec<u8>, bool)>,
}

struct Utf8Validator {
    remaining: u8,
    next_min: u8,
    next_max: u8,
    valid: bool,
}

struct ShebangClassifier {
    position: u64,
    active: bool,
    mode: ShebangMode,
    skip_env_argument: bool,
    token: [u8; 128],
    token_len: usize,
    token_overflow: bool,
    language: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum ShebangMode {
    Interpreter,
    EnvCommand,
}

struct LanguageScanner {
    utf8: Utf8Validator,
    shebang: ShebangClassifier,
    contains_nul: bool,
}

#[derive(Clone, Copy)]
enum VerifiedBlobContent {
    Binary,
    Text {
        shebang_language: Option<&'static str>,
    },
}

#[derive(Default)]
struct SearchStopFlags {
    file_limit: bool,
    byte_limit: bool,
    deadline: bool,
    result_limit: bool,
}

impl Utf8Validator {
    fn new() -> Self {
        Self {
            remaining: 0,
            next_min: 0x80,
            next_max: 0xbf,
            valid: true,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if !self.valid {
                return;
            }
            if self.remaining != 0 {
                if *byte < self.next_min || *byte > self.next_max {
                    self.valid = false;
                    return;
                }
                self.remaining -= 1;
                self.next_min = 0x80;
                self.next_max = 0xbf;
                continue;
            }

            match *byte {
                0x00..=0x7f => {}
                0xc2..=0xdf => self.remaining = 1,
                0xe0 => {
                    self.remaining = 2;
                    self.next_min = 0xa0;
                }
                0xe1..=0xec | 0xee..=0xef => self.remaining = 2,
                0xed => {
                    self.remaining = 2;
                    self.next_max = 0x9f;
                }
                0xf0 => {
                    self.remaining = 3;
                    self.next_min = 0x90;
                }
                0xf1..=0xf3 => self.remaining = 3,
                0xf4 => {
                    self.remaining = 3;
                    self.next_max = 0x8f;
                }
                _ => {
                    self.valid = false;
                    return;
                }
            }
        }
    }

    fn complete(&self) -> bool {
        self.valid && self.remaining == 0
    }
}

impl ShebangClassifier {
    fn new() -> Self {
        Self {
            position: 0,
            active: true,
            mode: ShebangMode::Interpreter,
            skip_env_argument: false,
            token: [0; 128],
            token_len: 0,
            token_overflow: false,
            language: None,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if !self.active {
                return;
            }

            match self.position {
                0 => self.active = *byte == b'#',
                1 => self.active = *byte == b'!',
                _ if *byte == b'\n' || *byte == b'\r' => {
                    self.finish_token();
                    self.active = false;
                }
                _ if byte.is_ascii_whitespace() => self.finish_token(),
                _ => {
                    if self.token_len < self.token.len() {
                        self.token[self.token_len] = *byte;
                        self.token_len += 1;
                    } else {
                        self.token_overflow = true;
                    }
                }
            }
            self.position = self.position.saturating_add(1);
        }
    }

    fn finish(mut self) -> Option<&'static str> {
        if self.active {
            self.finish_token();
        }
        self.language
    }

    fn finish_token(&mut self) {
        if self.token_len == 0 && !self.token_overflow {
            return;
        }
        if self.token_overflow {
            self.active = false;
            self.token_len = 0;
            self.token_overflow = false;
            return;
        }

        let token = &self.token[..self.token_len];
        match self.mode {
            ShebangMode::Interpreter => {
                let interpreter = shebang_basename(token);
                if interpreter == b"env" {
                    self.mode = ShebangMode::EnvCommand;
                } else {
                    self.language = shebang_token_language(interpreter);
                    self.active = false;
                }
            }
            ShebangMode::EnvCommand => {
                if self.skip_env_argument {
                    self.skip_env_argument = false;
                } else if shebang_env_assignment(token) {
                } else if let Some(skip_argument) = shebang_env_option(token) {
                    self.skip_env_argument = skip_argument;
                } else {
                    self.language = shebang_token_language(shebang_basename(token));
                    self.active = false;
                }
            }
        }
        self.token_len = 0;
        self.token_overflow = false;
    }
}

impl LanguageScanner {
    fn new() -> Self {
        Self {
            utf8: Utf8Validator::new(),
            shebang: ShebangClassifier::new(),
            contains_nul: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.contains_nul |= bytes.contains(&0);
        self.utf8.push(bytes);
        self.shebang.push(bytes);
    }

    fn finish(self) -> VerifiedBlobContent {
        if self.contains_nul || !self.utf8.complete() {
            return VerifiedBlobContent::Binary;
        }
        VerifiedBlobContent::Text {
            shebang_language: self.shebang.finish(),
        }
    }
}

impl VerifiedBlobContent {
    fn language(self, path: &[u8]) -> Option<&'static str> {
        match self {
            Self::Binary => None,
            Self::Text { shebang_language } => Some(
                filename_language(path)
                    .or(shebang_language)
                    .unwrap_or("Other"),
            ),
        }
    }
}

fn filename_language(path: &[u8]) -> Option<&'static str> {
    let filename = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    if filename == b"Dockerfile" || filename.starts_with(b"Dockerfile.") {
        return Some("Dockerfile");
    }
    let dot = filename.iter().rposition(|byte| *byte == b'.')?;
    let extension = &filename[dot + 1..];

    for (language, extensions) in [
        ("Elixir", &[b"ex".as_slice(), b"exs".as_slice()][..]),
        ("Erlang", &[b"erl".as_slice(), b"hrl".as_slice()][..]),
        ("Rust", &[b"rs".as_slice()][..]),
        (
            "JavaScript",
            &[
                b"js".as_slice(),
                b"mjs".as_slice(),
                b"cjs".as_slice(),
                b"jsx".as_slice(),
            ][..],
        ),
        (
            "TypeScript",
            &[
                b"ts".as_slice(),
                b"tsx".as_slice(),
                b"mts".as_slice(),
                b"cts".as_slice(),
            ][..],
        ),
        ("CSS", &[b"css".as_slice()][..]),
        (
            "HTML",
            &[b"html".as_slice(), b"htm".as_slice(), b"heex".as_slice()][..],
        ),
        ("Markdown", &[b"md".as_slice(), b"markdown".as_slice()][..]),
        ("JSON", &[b"json".as_slice()][..]),
        ("TOML", &[b"toml".as_slice()][..]),
        ("YAML", &[b"yml".as_slice(), b"yaml".as_slice()][..]),
        (
            "Shell",
            &[b"sh".as_slice(), b"bash".as_slice(), b"zsh".as_slice()][..],
        ),
        ("Python", &[b"py".as_slice()][..]),
        ("Ruby", &[b"rb".as_slice()][..]),
        ("Go", &[b"go".as_slice()][..]),
        ("Java", &[b"java".as_slice()][..]),
        ("C", &[b"c".as_slice(), b"h".as_slice()][..]),
        (
            "C++",
            &[
                b"cc".as_slice(),
                b"cpp".as_slice(),
                b"cxx".as_slice(),
                b"hpp".as_slice(),
                b"hh".as_slice(),
                b"hxx".as_slice(),
            ][..],
        ),
        ("SQL", &[b"sql".as_slice()][..]),
    ] {
        if extensions
            .iter()
            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        {
            return Some(language);
        }
    }
    None
}

fn shebang_token_language(token: &[u8]) -> Option<&'static str> {
    match token {
        b"elixir" | b"escript" => Some("Elixir"),
        b"python" | b"python3" => Some("Python"),
        b"node" | b"deno" | b"bun" => Some("JavaScript"),
        b"bash" | b"sh" | b"zsh" => Some("Shell"),
        b"ruby" => Some("Ruby"),
        _ => None,
    }
}

fn shebang_basename(token: &[u8]) -> &[u8] {
    token.rsplit(|byte| *byte == b'/').next().unwrap_or(token)
}

fn shebang_env_assignment(token: &[u8]) -> bool {
    let Some(equals) = token.iter().position(|byte| *byte == b'=') else {
        return false;
    };
    let name = &token[..equals];
    name.first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn shebang_env_option(token: &[u8]) -> Option<bool> {
    match token {
        b"-i"
        | b"--ignore-environment"
        | b"-0"
        | b"--null"
        | b"-v"
        | b"--debug"
        | b"--"
        | b"-S"
        | b"--split-string" => Some(false),
        b"-u" | b"--unset" | b"-C" | b"--chdir" => Some(true),
        _ if token.starts_with(b"-u") && token.len() > 2 => Some(false),
        _ if token.starts_with(b"-C") && token.len() > 2 => Some(false),
        _ if token.starts_with(b"--unset=") || token.starts_with(b"--chdir=") => Some(false),
        _ => None,
    }
}

fn to_error<E: std::fmt::Display>(error: E) -> String {
    error.to_string()
}

fn native_error(kind: &'static str, detail: impl std::fmt::Display) -> NativeError {
    (kind.to_string(), detail.to_string())
}

fn diff_read_error<E>(error: E) -> NativeError
where
    E: std::error::Error + 'static,
{
    let kind = if error_chain_contains_storage_io(&error) {
        "storage_unavailable"
    } else {
        "corrupt_repository"
    };
    native_error(kind, error)
}

fn error_chain_contains_storage_io(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);

    while let Some(error) = current {
        if let Some(loose_error) = error.downcast_ref::<gix::odb::loose::find::Error>() {
            match loose_error {
                gix::odb::loose::find::Error::Io { action, .. } if *action == "inflate" => {
                    return false;
                }
                gix::odb::loose::find::Error::Io { source, action, .. }
                    if *action == "open or map" =>
                {
                    current = Some(source);
                    continue;
                }
                _ => return false,
            }
        }

        if matches!(
            error.downcast_ref::<gix::odb::store::load_index::Error>(),
            Some(gix::odb::store::load_index::Error::Inaccessible(_))
        ) {
            return true;
        }

        if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
            match io_error.get_ref() {
                Some(inner) => {
                    current = Some(inner);
                    continue;
                }
                None => return true,
            }
        }
        current = error.source();
    }

    false
}

fn error_chain_contains_merge_byte_limit(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.downcast_ref::<MergeByteLimitError>().is_some() {
            return true;
        }
        current = error.source();
    }
    false
}

fn merge_operation_error<E>(error: E) -> NativeError
where
    E: std::error::Error + 'static,
{
    if error_chain_contains_merge_byte_limit(&error) {
        native_error("merge_byte_limit", error)
    } else if error_chain_contains_storage_io(&error) {
        native_error("storage_unavailable", error)
    } else {
        native_error("corrupt_repository", error)
    }
}

fn merge_boxed_operation_error(error: gix_object::write::Error) -> NativeError {
    if error_chain_contains_merge_byte_limit(error.as_ref()) {
        native_error("merge_byte_limit", error)
    } else if error_chain_contains_storage_io(error.as_ref()) {
        native_error("storage_unavailable", error)
    } else {
        native_error("corrupt_repository", error)
    }
}

fn bounded_blob_native_error(error: bounded_blob::Error) -> NativeError {
    let kind = match error.kind() {
        bounded_blob::ErrorKind::StorageUnavailable => "storage_unavailable",
        bounded_blob::ErrorKind::CorruptRepository => "corrupt_repository",
        bounded_blob::ErrorKind::WorkLimit => "scan_work_limit",
        bounded_blob::ErrorKind::Stopped => "scan_timeout",
    };
    native_error(kind, error)
}

fn open_repository(path: &str) -> Result<gix::Repository, NativeError> {
    std::fs::metadata(path).map_err(|error| native_error("storage_unavailable", error))?;
    gix::open(Path::new(path)).map_err(open_error)
}

fn open_error(error: gix::open::Error) -> NativeError {
    let kind = match &error {
        gix::open::Error::Io(_) => "storage_unavailable",
        gix::open::Error::Config(gix::config::Error::Io { .. }) => "storage_unavailable",
        _ => "invalid_repository",
    };

    native_error(kind, error)
}

fn open_bare_repository(path: &str) -> Result<gix::Repository, NativeError> {
    let repo = open_repository(path)?;

    if repo.is_bare() {
        Ok(repo)
    } else {
        Err(native_error("invalid_repository", "repository is not bare"))
    }
}

fn open_physical_bare_repository(path: &str) -> Result<gix::Repository, NativeError> {
    let mut repo = open_bare_repository(path)?;
    repo.objects.ignore_replacements = true;
    Ok(repo)
}

fn open_bounded_physical_bare_repository(
    path: &str,
    allocation_limit: u64,
) -> Result<gix::Repository, NativeError> {
    std::fs::metadata(path).map_err(|error| native_error("storage_unavailable", error))?;
    let options = gix::open::Options::isolated()
        .config_overrides([format!("gitoxide.objects.allocLimit={allocation_limit}")]);
    let mut repo = gix::open_opts(Path::new(path), options).map_err(open_error)?;
    if !repo.is_bare() {
        return Err(native_error("invalid_repository", "repository is not bare"));
    }
    repo.objects.ignore_replacements = true;
    Ok(repo)
}

#[rustler::nif(schedule = "DirtyIo")]
fn init_bare(path: String) -> Result<String, String> {
    let repo = gix::init_bare(Path::new(&path)).map_err(to_error)?;
    Ok(repo.path().to_string_lossy().into_owned())
}

#[rustler::nif(schedule = "DirtyIo")]
fn is_bare_repository(path: String) -> Result<bool, NativeError> {
    open_bare_repository(&path)?;
    Ok(true)
}

#[rustler::nif(schedule = "DirtyIo")]
fn empty(path: String) -> Result<bool, NativeError> {
    let repo = open_bare_repository(&path)?;
    let references = repo
        .references()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let mut refs = references
        .all()
        .map_err(|error| native_error("corrupt_repository", error))?;

    match refs.next() {
        None => Ok(true),
        Some(Ok(_reference)) => Ok(false),
        Some(Err(error)) => Err(native_error("corrupt_repository", error)),
    }
}

#[rustler::nif(schedule = "DirtyIo")]
fn list_refs(path: String) -> Result<Vec<(String, String, String)>, NativeError> {
    let repo = open_bare_repository(&path)?;
    let references = repo
        .references()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let refs = references
        .all()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let mut result = Vec::new();

    for reference in refs {
        let reference = reference.map_err(|error| native_error("corrupt_repository", error))?;
        let name = reference.name().as_bstr().to_string();

        if let Some(kind) = ref_kind(&name) {
            if let Some(target) = reference.try_id() {
                result.push((name, kind.to_string(), target.to_string()));
            }
        }
    }

    Ok(result)
}

#[rustler::nif(schedule = "DirtyIo")]
fn exact_ref(
    path: String,
    full_name: Vec<u8>,
    deadline_ms: u64,
) -> Result<Option<String>, NativeError> {
    let deadline = Instant::now() + Duration::from_millis(deadline_ms);
    let repo = open_bare_repository(&path)?;
    check_ref_deadline(deadline)?;

    if !valid_full_ref_name(&full_name) {
        return Err(native_error(
            "invalid_ref",
            "reference name is not canonical",
        ));
    }

    let result = match direct_ref_target(&repo, &full_name)? {
        DirectRefTarget::Missing => None,
        DirectRefTarget::Object(target) => Some(target.to_string()),
        DirectRefTarget::Symbolic => {
            return Err(native_error(
                "corrupt_repository",
                "reference has no direct object target",
            ));
        }
    };

    check_ref_deadline(deadline)?;
    Ok(result)
}

fn ref_kind(name: &str) -> Option<&'static str> {
    if name.starts_with("refs/heads/") {
        Some("branch")
    } else if name.starts_with("refs/tags/") {
        Some("tag")
    } else {
        None
    }
}

fn ref_kind_bytes(name: &[u8]) -> Option<&'static str> {
    if name.starts_with(b"refs/heads/") {
        Some("branch")
    } else if name.starts_with(b"refs/tags/") {
        Some("tag")
    } else {
        None
    }
}

impl ScannedRef {
    fn into_native(self) -> NativeRef {
        (self.name, self.kind.to_string(), self.target)
    }
}

impl RefSummaryBuilder {
    fn new() -> Self {
        Self {
            branch_count: 0,
            tag_count: 0,
            branches: Vec::with_capacity(REF_SAMPLE_LIMIT),
            tags: Vec::with_capacity(REF_SAMPLE_LIMIT),
        }
    }

    fn record(&mut self, reference: &ScannedRef) {
        match reference.kind {
            "branch" => {
                self.branch_count += 1;

                if self.branches.len() < REF_SAMPLE_LIMIT {
                    self.branches.push(reference.clone());
                }
            }
            "tag" => {
                self.tag_count += 1;

                if self.tags.len() < REF_SAMPLE_LIMIT {
                    self.tags.push(reference.clone());
                }
            }
            _ => unreachable!("only branch and tag refs reach the summary builder"),
        }
    }

    fn finish(mut self, selected: Option<ScannedRef>) -> NativeRefSummary {
        if let Some(selected) = selected {
            let sample = match selected.kind {
                "branch" => &mut self.branches,
                "tag" => &mut self.tags,
                _ => unreachable!("only branch and tag refs can be selected"),
            };

            if !sample
                .iter()
                .any(|reference| reference.name == selected.name)
            {
                sample.push(selected);
                sample.sort_by(|left, right| left.name.cmp(&right.name));
            }
        }

        let refs_truncated =
            self.branch_count > REF_SAMPLE_LIMIT || self.tag_count > REF_SAMPLE_LIMIT;

        (
            self.branch_count,
            self.tag_count,
            self.branches
                .into_iter()
                .map(ScannedRef::into_native)
                .collect(),
            self.tags.into_iter().map(ScannedRef::into_native).collect(),
            refs_truncated,
        )
    }
}

fn check_ref_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "scan_timeout",
            "reference scan exceeded the five-second deadline",
        ))
    } else {
        Ok(())
    }
}

fn scan_direct_refs(
    path: &str,
    deadline: Instant,
    mut visit: impl FnMut(ScannedRef),
) -> Result<(), NativeError> {
    let repo = open_bare_repository(path)?;
    check_ref_deadline(deadline)?;

    let references = repo
        .references()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let refs = references
        .all()
        .map_err(|error| native_error("corrupt_repository", error))?;

    // gix's loose-then-packed overlay iterator yields refs sorted by full-name bytes. Keeping
    // only a prefix or one requested page is therefore bounded without collecting all refs.
    for reference in refs {
        check_ref_deadline(deadline)?;
        let reference = reference.map_err(|error| native_error("corrupt_repository", error))?;
        let name = reference.name().as_bstr().to_vec();

        if let (Some(kind), Some(target)) = (ref_kind_bytes(&name), reference.try_id()) {
            visit(ScannedRef {
                name,
                kind,
                target: target.to_string(),
            });
        }
    }

    check_ref_deadline(deadline)
}

#[rustler::nif(schedule = "DirtyIo")]
fn ref_summary(
    path: String,
    selected_ref: Option<Vec<u8>>,
) -> Result<NativeRefSummary, NativeError> {
    let deadline = Instant::now() + REF_SCAN_DEADLINE;
    let mut summary = RefSummaryBuilder::new();
    let mut selected = None;

    scan_direct_refs(&path, deadline, |reference| {
        if selected_ref.as_deref() == Some(reference.name.as_slice()) {
            selected = Some(reference.clone());
        }

        summary.record(&reference);
    })?;

    Ok(summary.finish(selected))
}

#[rustler::nif(schedule = "DirtyIo")]
fn ref_page(
    path: String,
    kind: String,
    page: String,
    per_page: usize,
) -> Result<(Vec<NativeRef>, usize), NativeError> {
    if !matches!(kind.as_str(), "branch" | "tag") {
        return Err(native_error("ref_not_found", "invalid reference page"));
    }

    let page = page.parse::<usize>().unwrap_or(usize::MAX);
    if page == 0 {
        return Err(native_error("ref_not_found", "invalid reference page"));
    }

    let per_page = per_page.clamp(1, REF_PAGE_LIMIT);
    let start = page.saturating_sub(1).saturating_mul(per_page);
    let end = start.saturating_add(per_page);
    let mut total = 0usize;
    let mut page_refs = Vec::with_capacity(per_page);
    let deadline = Instant::now() + REF_SCAN_DEADLINE;

    scan_direct_refs(&path, deadline, |reference| {
        if reference.kind == kind {
            if total >= start && total < end {
                page_refs.push(reference.into_native());
            }

            total += 1;
        }
    })?;

    Ok((page_refs, total))
}

#[rustler::nif(schedule = "DirtyIo")]
fn ref_summary_for_route(
    path: String,
    route_segments: Vec<Vec<u8>>,
) -> Result<(NativeRefSummary, String, Vec<u8>, Vec<u8>), NativeError> {
    let deadline = Instant::now() + REF_SCAN_DEADLINE;
    let route_path = join_route_segments(&route_segments);
    check_ref_deadline(deadline)?;
    let declared_kind = declared_route_kind(&route_segments);
    let mut canonical_match = None;
    let mut branch_match = None;
    let mut tag_match = None;
    let mut summary = RefSummaryBuilder::new();

    scan_direct_refs(&path, deadline, |reference| {
        summary.record(&reference);

        match declared_kind {
            Some(kind) if kind == reference.kind => {
                maybe_record_route_match(
                    &mut canonical_match,
                    &route_path,
                    reference.name.clone(),
                    reference,
                );
            }
            Some(_) => {}
            None => {
                let selector_full_name = match reference.kind {
                    "branch" => reference
                        .name
                        .strip_prefix(b"refs/heads/")
                        .expect("branch refs have the branch prefix")
                        .to_vec(),
                    "tag" => reference
                        .name
                        .strip_prefix(b"refs/tags/")
                        .expect("tag refs have the tag prefix")
                        .to_vec(),
                    _ => unreachable!("only branch and tag refs reach route matching"),
                };
                let destination = if reference.kind == "branch" {
                    &mut branch_match
                } else {
                    &mut tag_match
                };

                maybe_record_route_match(destination, &route_path, selector_full_name, reference);
            }
        }
    })?;

    let (selector_kind, matched) = match declared_kind {
        Some(kind) => (kind, canonical_match),
        None => ("legacy", branch_match.or(tag_match)),
    };
    let matched = matched
        .ok_or_else(|| native_error("ref_not_found", "route does not contain an existing ref"))?;

    Ok((
        summary.finish(Some(matched.reference)),
        selector_kind.to_string(),
        matched.selector_full_name,
        matched.repository_path,
    ))
}

fn declared_route_kind(route_segments: &[Vec<u8>]) -> Option<&'static str> {
    match route_segments {
        [refs, declared_kind, ..]
            if refs.as_slice() == b"refs" && declared_kind.as_slice() == b"heads" =>
        {
            Some("branch")
        }
        [refs, declared_kind, ..]
            if refs.as_slice() == b"refs" && declared_kind.as_slice() == b"tags" =>
        {
            Some("tag")
        }
        _ => None,
    }
}

fn join_route_segments(route_segments: &[Vec<u8>]) -> Vec<u8> {
    let byte_count = route_segments.iter().map(Vec::len).sum::<usize>();
    let mut route_path =
        Vec::with_capacity(byte_count.saturating_add(route_segments.len().saturating_sub(1)));

    for (index, segment) in route_segments.iter().enumerate() {
        if index != 0 {
            route_path.push(b'/');
        }
        route_path.extend_from_slice(segment);
    }

    route_path
}

fn maybe_record_route_match(
    matched: &mut Option<RouteMatch>,
    route_path: &[u8],
    selector_full_name: Vec<u8>,
    reference: ScannedRef,
) {
    let repository_path = if route_path == selector_full_name.as_slice() {
        Some(&[][..])
    } else {
        route_path
            .strip_prefix(selector_full_name.as_slice())
            .and_then(|suffix| suffix.strip_prefix(b"/"))
    };

    if let Some(repository_path) = repository_path {
        let replace = matched
            .as_ref()
            .is_none_or(|current| selector_full_name.len() > current.selector_full_name.len());

        if replace {
            *matched = Some(RouteMatch {
                reference,
                selector_full_name,
                repository_path: repository_path.to_vec(),
            });
        }
    }
}

#[rustler::nif(schedule = "DirtyIo")]
fn resolve_snapshot(
    path: String,
    selector_kind: String,
    full_name: Vec<u8>,
) -> Result<(String, Vec<u8>, String), NativeError> {
    let deadline = Instant::now() + REF_SCAN_DEADLINE;
    let repo = open_bare_repository(&path)?;
    check_ref_deadline(deadline)?;

    let (resolved_kind, resolved_ref, target) = match selector_kind.as_str() {
        "branch" if valid_canonical_ref(&full_name, b"refs/heads/") => (
            "branch",
            full_name.clone(),
            require_direct_ref_target(&repo, &full_name)?,
        ),
        "tag" if valid_canonical_ref(&full_name, b"refs/tags/") => (
            "tag",
            full_name.clone(),
            require_direct_ref_target(&repo, &full_name)?,
        ),
        "legacy" if !full_name.is_empty() => resolve_legacy_ref(&repo, &full_name)?,
        _ => {
            return Err(native_error(
                "ref_not_found",
                "reference selector is not canonical",
            ));
        }
    };

    let oid = resolve_snapshot_target(
        &repo,
        target,
        resolved_kind == "tag",
        &resolved_ref,
        deadline,
    )?;

    Ok((resolved_kind.to_string(), resolved_ref, oid))
}

fn resolve_legacy_ref(
    repo: &gix::Repository,
    full_name: &[u8],
) -> Result<(&'static str, Vec<u8>, gix_hash::ObjectId), NativeError> {
    let branch_ref = prefixed_ref(b"refs/heads/", full_name);

    if !valid_full_ref_name(&branch_ref) {
        return Err(native_error(
            "ref_not_found",
            "legacy reference selector is malformed",
        ));
    }

    match direct_ref_target(repo, &branch_ref)? {
        DirectRefTarget::Object(target) => return Ok(("branch", branch_ref, target)),
        DirectRefTarget::Symbolic => {
            return Err(native_error(
                "ref_not_found",
                format!(
                    "reference {:?} has no direct object target",
                    display_ref(&branch_ref)
                ),
            ));
        }
        DirectRefTarget::Missing => {}
    }

    let tag_ref = prefixed_ref(b"refs/tags/", full_name);
    let target = require_direct_ref_target(repo, &tag_ref)?;
    Ok(("tag", tag_ref, target))
}

fn valid_canonical_ref(full_name: &[u8], prefix: &[u8]) -> bool {
    full_name
        .strip_prefix(prefix)
        .is_some_and(|short_name| !short_name.is_empty())
        && valid_full_ref_name(full_name)
}

fn valid_full_ref_name(full_name: &[u8]) -> bool {
    <&gix_ref::FullNameRef>::try_from(full_name.as_bstr()).is_ok()
}

#[rustler::nif]
fn tracking_ref_name(namespace: String, source_ref: String) -> Result<String, NativeError> {
    validated_tracking_ref_name(&namespace, &source_ref).map(|(name, _kind)| name.to_string())
}

#[derive(Clone, Copy)]
enum TrackingRefKind {
    Branch,
    Tag,
}

fn validated_tracking_ref_name(
    namespace: &str,
    source_ref: &str,
) -> Result<(gix_ref::FullName, TrackingRefKind), NativeError> {
    const NAMESPACE_LIMIT: usize = 64;
    const SOURCE_REF_LIMIT: usize = 1_024;

    let namespace_valid = !namespace.is_empty()
        && namespace.len() <= NAMESPACE_LIMIT
        && namespace
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));

    if !namespace_valid {
        return Err(native_error(
            "invalid_ref",
            "tracking namespace must be one bounded ASCII identifier",
        ));
    }

    if source_ref.len() > SOURCE_REF_LIMIT {
        return Err(native_error(
            "invalid_ref",
            "tracking source exceeds the reference-name byte limit",
        ));
    }

    let (relative_ref, kind) = source_ref
        .strip_prefix("refs/heads/")
        .map(|suffix| (format!("heads/{suffix}"), TrackingRefKind::Branch))
        .or_else(|| {
            source_ref
                .strip_prefix("refs/tags/")
                .map(|suffix| (format!("tags/{suffix}"), TrackingRefKind::Tag))
        })
        .filter(|(relative, _kind)| !relative.ends_with('/'))
        .ok_or_else(|| {
            native_error(
                "invalid_ref",
                "tracking source must be a canonical full branch or tag ref",
            )
        })?;

    gix_ref::FullName::try_from(source_ref).map_err(|error| native_error("invalid_ref", error))?;

    let tracking_ref = format!("refs/fornacast/mirrors/{namespace}/{relative_ref}");
    gix_ref::FullName::try_from(tracking_ref.as_str())
        .map(|name| (name, kind))
        .map_err(|error| native_error("invalid_ref", error))
}

fn prefixed_ref(prefix: &[u8], full_name: &[u8]) -> Vec<u8> {
    let mut reference = Vec::with_capacity(prefix.len().saturating_add(full_name.len()));
    reference.extend_from_slice(prefix);
    reference.extend_from_slice(full_name);
    reference
}

fn display_ref(full_name: &[u8]) -> String {
    String::from_utf8_lossy(full_name).into_owned()
}

fn require_direct_ref_target(
    repo: &gix::Repository,
    full_name: &[u8],
) -> Result<gix_hash::ObjectId, NativeError> {
    match direct_ref_target(repo, full_name)? {
        DirectRefTarget::Object(target) => Ok(target),
        DirectRefTarget::Missing => Err(native_error(
            "ref_not_found",
            format!("reference {:?} was not found", display_ref(full_name)),
        )),
        DirectRefTarget::Symbolic => Err(native_error(
            "ref_not_found",
            format!(
                "reference {:?} has no direct object target",
                display_ref(full_name)
            ),
        )),
    }
}

fn direct_ref_target(
    repo: &gix::Repository,
    full_name: &[u8],
) -> Result<DirectRefTarget, NativeError> {
    match repo
        .try_find_reference(full_name.as_bstr())
        .map_err(|error| native_error("corrupt_repository", error))?
    {
        None => Ok(DirectRefTarget::Missing),
        Some(reference) => match reference.try_id() {
            Some(target) => Ok(DirectRefTarget::Object(target.detach())),
            None => Ok(DirectRefTarget::Symbolic),
        },
    }
}

fn resolve_snapshot_target(
    repo: &gix::Repository,
    target: gix_hash::ObjectId,
    peel_tags: bool,
    full_name: &[u8],
    deadline: Instant,
) -> Result<String, NativeError> {
    let mut next = target;
    let mut seen = BTreeSet::new();
    let mut expected_kind = None;

    loop {
        check_ref_deadline(deadline)?;
        let oid = next.to_string();

        if !seen.insert(oid.clone()) {
            return Err(native_error(
                "ref_not_found",
                format!(
                    "reference {:?} contains a tag cycle",
                    display_ref(full_name)
                ),
            ));
        }

        let prefix = bounded_blob::read_object_prefix(repo, next, SNAPSHOT_OBJECT_PREFIX_LIMIT)
            .map_err(bounded_blob_native_error)?;
        check_ref_deadline(deadline)?;

        if expected_kind.is_some_and(|expected_kind| prefix.kind != expected_kind) {
            return Err(native_error(
                "corrupt_repository",
                format!(
                    "tag target {oid} declares {}, found {}",
                    expected_kind.expect("checked above"),
                    prefix.kind
                ),
            ));
        }

        match prefix.kind {
            gix_object::Kind::Commit => return Ok(oid),
            gix_object::Kind::Tag if peel_tags => {
                let (target, target_kind) = tag_target_from_prefix(&prefix.data, next.kind())?;
                next = target;
                expected_kind = Some(target_kind);
            }
            gix_object::Kind::Tag | gix_object::Kind::Tree | gix_object::Kind::Blob => {
                return Err(native_error(
                    "ref_not_found",
                    format!(
                        "reference {:?} does not resolve directly to a commit",
                        display_ref(full_name)
                    ),
                ));
            }
        }
    }
}

fn tag_target_from_prefix(
    data: &[u8],
    hash_kind: gix_hash::Kind,
) -> Result<(gix_hash::ObjectId, gix_object::Kind), NativeError> {
    use gix_object::tag::ref_iter::Token;

    let mut tokens = gix_object::TagRefIter::from_bytes(data, hash_kind);
    let target = match tokens.next() {
        Some(Ok(Token::Target { id })) => id,
        Some(Ok(_)) | None => {
            return Err(native_error(
                "corrupt_repository",
                "annotated tag is missing its target",
            ));
        }
        Some(Err(error)) => return Err(native_error("corrupt_repository", error)),
    };
    let target_kind = match tokens.next() {
        Some(Ok(Token::TargetKind(kind))) => kind,
        Some(Ok(_)) | None => {
            return Err(native_error(
                "corrupt_repository",
                "annotated tag is missing its target kind",
            ));
        }
        Some(Err(error)) => return Err(native_error("corrupt_repository", error)),
    };
    match tokens.next() {
        Some(Ok(Token::Name(_))) => {}
        Some(Ok(_)) | None => {
            return Err(native_error(
                "corrupt_repository",
                "annotated tag is missing its tag name",
            ));
        }
        Some(Err(error)) => return Err(native_error("corrupt_repository", error)),
    }

    Ok((target, target_kind))
}

#[rustler::nif(schedule = "DirtyIo")]
fn commit_summary(
    path: String,
    snapshot_oid: String,
    deadline_ms: u64,
) -> Result<(usize, NativeCommit), NativeError> {
    let deadline = Instant::now() + commit_scan_duration(deadline_ms);
    let repo = open_physical_bare_repository(&path)?;
    let graph = walk_commit_graph(&repo, &snapshot_oid, deadline)?;
    let count = graph.ordered.len();
    let tip = graph.tip;
    drop(graph);
    let latest = hydrate_commit(&repo, tip, deadline)?;

    Ok((count, latest))
}

#[rustler::nif(schedule = "DirtyIo")]
fn commit_page(
    path: String,
    snapshot_oid: String,
    page: String,
    per_page: usize,
    deadline_ms: u64,
) -> Result<(Vec<NativeCommit>, usize), NativeError> {
    let page = page.parse::<usize>().unwrap_or(usize::MAX);
    if page == 0 {
        return Err(native_error("commit_not_found", "invalid commit page"));
    }

    let deadline = Instant::now() + commit_scan_duration(deadline_ms);
    let repo = open_physical_bare_repository(&path)?;
    let graph = walk_commit_graph(&repo, &snapshot_oid, deadline)?;
    let total = graph.ordered.len();
    let window = commit_page_window(total, page, per_page);
    let selected_oids = graph.ordered[window.start..window.end].to_vec();
    drop(graph);
    let mut commits = Vec::with_capacity(selected_oids.len());

    for oid in selected_oids {
        check_commit_deadline(deadline)?;
        commits.push(hydrate_commit(&repo, oid, deadline)?);
    }

    check_commit_deadline(deadline)?;
    Ok((commits, total))
}

#[rustler::nif(schedule = "DirtyIo")]
fn commit_range_page(
    path: String,
    base_oid: String,
    head_oid: String,
    page: String,
    per_page: usize,
    commit_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> Result<(Vec<NativeRangeCommit>, usize), NativeError> {
    commit_range_page_impl(
        &path,
        &base_oid,
        &head_oid,
        &page,
        per_page,
        commit_limit,
        byte_limit,
        deadline_ms,
    )
}

fn commit_range_page_impl(
    path: &str,
    base_oid: &str,
    head_oid: &str,
    page: &str,
    per_page: usize,
    commit_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> Result<(Vec<NativeRangeCommit>, usize), NativeError> {
    let page = comparison_page(page)?;
    let deadline = Instant::now() + commit_scan_duration(deadline_ms);
    check_commit_deadline(deadline)?;
    let repo = open_physical_bare_repository(path)?;
    let mut budget = ComparisonCommitBudget::new(commit_limit, byte_limit);
    let base_graph = walk_comparison_commit_graph(&repo, base_oid, deadline, &mut budget)?;
    let head_graph = walk_comparison_commit_graph(&repo, head_oid, deadline, &mut budget)?;
    let range = head_graph
        .ordered
        .into_iter()
        .filter(|oid| !base_graph.nodes.contains_key(oid))
        .collect::<Vec<_>>();
    let total = range.len();
    let window = commit_range_page_window(total, page, per_page);
    let mut commits = Vec::with_capacity(window.end.saturating_sub(window.start));

    for oid in &range[window.start..window.end] {
        check_commit_deadline(deadline)?;
        commits.push(hydrate_range_commit(&repo, *oid, deadline)?);
    }
    check_commit_deadline(deadline)?;
    Ok((commits, total))
}

#[rustler::nif(schedule = "DirtyIo")]
fn read_tree_with_history(
    path: String,
    snapshot_oid: String,
    tree_path: Vec<u8>,
    page: String,
    per_page: usize,
    deadline_ms: u64,
) -> Result<(Vec<NativeTreeHistoryEntry>, usize), NativeError> {
    read_tree_with_history_impl(path, snapshot_oid, tree_path, page, per_page, deadline_ms)
}

fn read_tree_with_history_impl(
    path: String,
    snapshot_oid: String,
    tree_path: Vec<u8>,
    page: String,
    per_page: usize,
    deadline_ms: u64,
) -> Result<(Vec<NativeTreeHistoryEntry>, usize), NativeError> {
    let page = page.parse::<usize>().unwrap_or(usize::MAX);
    if page == 0 {
        return Err(native_error("path_not_found", "invalid tree page"));
    }

    let components = safe_git_path_components(&tree_path)?;
    let deadline = Instant::now() + commit_scan_duration(deadline_ms);
    let repo = open_physical_bare_repository(&path)?;
    check_tree_history_deadline(deadline)?;
    let tip = gix_hash::ObjectId::from_hex(snapshot_oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let tip_node = load_commit_node(&repo, tip, CommitPosition::Tip, deadline)?;
    let selected_tree = tree_for_git_path(&repo, tip_node.tree, &components, true, deadline)?
        .expect("required selected tree must be present");
    let (total, directory_count) = count_direct_tree_entries(&selected_tree, deadline)?;
    let window = tree_page_window(total, page, per_page);
    let selected =
        retain_direct_tree_page(&selected_tree, total, directory_count, &window, deadline)?;
    let graph = walk_tree_history_graph(&repo, &snapshot_oid, deadline)?;

    if selected.is_empty() {
        check_tree_history_deadline(deadline)?;
        return Ok((Vec::new(), total));
    }

    let selected_names = selected
        .iter()
        .map(|entry| entry.name.clone())
        .collect::<BTreeSet<_>>();
    let mut latest_commits = BTreeMap::<Vec<u8>, NativeTreeCommit>::new();

    for oid in &graph.ordered {
        check_tree_history_deadline(deadline)?;
        let node = graph
            .nodes
            .get(oid)
            .ok_or_else(|| native_error("corrupt_repository", "commit graph node is missing"))?;
        let current_tree = tree_for_git_path(&repo, node.tree, &components, false, deadline)?;
        let parent_tree = match node.parents.first() {
            Some(parent_oid) => {
                let parent = graph.nodes.get(parent_oid).ok_or_else(|| {
                    native_error("corrupt_repository", "first parent graph node is missing")
                })?;
                tree_for_git_path(&repo, parent.tree, &components, false, deadline)?
            }
            None => None,
        };

        if current_tree.as_ref().map(|tree| tree.id) == parent_tree.as_ref().map(|tree| tree.id) {
            continue;
        }

        let current_states =
            retained_tree_states(current_tree.as_ref(), &selected_names, deadline)?;
        let parent_states = retained_tree_states(parent_tree.as_ref(), &selected_names, deadline)?;
        let touched = selected
            .iter()
            .filter(|entry| !latest_commits.contains_key(&entry.name))
            .filter(|entry| current_states.get(&entry.name) != parent_states.get(&entry.name))
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>();

        if touched.is_empty() {
            continue;
        }

        let commit = hydrate_tree_commit(&repo, *oid, deadline)?;
        for name in touched {
            latest_commits.insert(name, commit.clone());
        }

        if latest_commits.len() == selected.len() {
            break;
        }
    }

    let mut rows = Vec::with_capacity(selected.len());
    for entry in selected {
        let latest_commit = latest_commits.remove(&entry.name).ok_or_else(|| {
            native_error(
                "corrupt_repository",
                "current tree entry has no reachable introducing commit",
            )
        })?;
        rows.push((
            entry.name,
            entry.kind.to_string(),
            entry.mode,
            entry.oid.to_string(),
            latest_commit,
        ));
    }

    check_tree_history_deadline(deadline)?;
    Ok((rows, total))
}

fn walk_tree_history_graph(
    repo: &gix::Repository,
    snapshot_oid: &str,
    deadline: Instant,
) -> Result<OrderedCommitGraph, NativeError> {
    #[cfg(test)]
    TREE_HISTORY_GRAPH_WALKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    walk_commit_graph(repo, snapshot_oid, deadline)
}

fn safe_git_path_components(path: &[u8]) -> Result<Vec<&[u8]>, NativeError> {
    if path.is_empty() {
        return Ok(Vec::new());
    }

    let components = path.split(|byte| *byte == b'/').collect::<Vec<_>>();
    if components.iter().any(|component| {
        component.is_empty() || *component == b"." || *component == b".." || component.contains(&0)
    }) {
        return Err(native_error(
            "path_not_found",
            "tree path contains an unsafe component",
        ));
    }

    Ok(components)
}

fn tree_for_git_path<'repo>(
    repo: &'repo gix::Repository,
    root_tree: gix_hash::ObjectId,
    components: &[&[u8]],
    required: bool,
    deadline: Instant,
) -> Result<Option<gix::Tree<'repo>>, NativeError> {
    let mut tree = load_physical_tree(repo, root_tree, deadline)?;

    for component in components {
        check_tree_history_deadline(deadline)?;
        let state = find_raw_tree_entry(&tree, component, deadline)?;
        let Some(state) = state else {
            return if required {
                Err(native_error("path_not_found", "tree path was not found"))
            } else {
                Ok(None)
            };
        };
        if !state.is_tree {
            return if required {
                Err(native_error(
                    "path_not_found",
                    "path does not point to a tree",
                ))
            } else {
                Ok(None)
            };
        }
        tree = load_physical_tree(repo, state.oid, deadline)?;
    }

    check_tree_history_deadline(deadline)?;
    Ok(Some(tree))
}

fn load_physical_tree<'repo>(
    repo: &'repo gix::Repository,
    oid: gix_hash::ObjectId,
    deadline: Instant,
) -> Result<gix::Tree<'repo>, NativeError> {
    check_tree_history_deadline(deadline)?;
    let object = match repo.find_object(oid) {
        Ok(object) => object,
        Err(error @ gix_object::find::existing::Error::NotFound { .. }) => {
            return Err(native_error("corrupt_repository", error));
        }
        Err(gix_object::find::existing::Error::Find(error)) => {
            let kind = if error_chain_contains_storage_io(error.as_ref()) {
                "storage_unavailable"
            } else {
                "corrupt_repository"
            };
            return Err(native_error(kind, error));
        }
    };

    let tree = object
        .try_into_tree()
        .map_err(|error| native_error("corrupt_repository", error))?;
    check_tree_history_deadline(deadline)?;
    Ok(tree)
}

fn find_raw_tree_entry(
    tree: &gix::Tree<'_>,
    name: &[u8],
    deadline: Instant,
) -> Result<Option<TreeEntryState>, NativeError> {
    let mut previous = None;
    let mut found = None;

    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        check_tree_history_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        let filename: &[u8] = entry.filename.as_ref();
        validate_tree_entry(&mut previous, filename, entry.mode.value())?;
        if filename == name {
            let state = TreeEntryState {
                mode: entry.mode.value(),
                oid: entry.oid.to_owned(),
                is_tree: entry.mode.is_tree(),
            };
            if found.replace(state).is_some() {
                return Err(native_error(
                    "corrupt_repository",
                    "tree contains a duplicate selected entry name",
                ));
            }
        }
    }

    check_tree_history_deadline(deadline)?;
    Ok(found)
}

fn count_direct_tree_entries(
    tree: &gix::Tree<'_>,
    deadline: Instant,
) -> Result<(usize, usize), NativeError> {
    let mut previous = None;
    let mut total = 0_usize;
    let mut directory_count = 0_usize;

    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        check_tree_history_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        validate_tree_entry(&mut previous, entry.filename.as_ref(), entry.mode.value())?;
        total = total
            .checked_add(1)
            .ok_or_else(|| native_error("corrupt_repository", "tree entry count overflow"))?;
        if entry.mode.is_tree() {
            directory_count = directory_count.checked_add(1).ok_or_else(|| {
                native_error("corrupt_repository", "tree directory count overflow")
            })?;
        }
    }

    if directory_count != 0 && directory_count != total {
        validate_cross_kind_tree_names(tree, deadline)?;
    }

    check_tree_history_deadline(deadline)?;
    Ok((total, directory_count))
}

fn validate_cross_kind_tree_names(
    tree: &gix::Tree<'_>,
    deadline: Instant,
) -> Result<(), NativeError> {
    let mut directory_cursor = None::<Vec<u8>>;
    let mut non_directory_cursor = None::<Vec<u8>>;
    let mut directories = Vec::<Vec<u8>>::new();
    let mut non_directories = Vec::<Vec<u8>>::new();
    let mut directory_index = 0_usize;
    let mut non_directory_index = 0_usize;

    loop {
        check_tree_history_deadline(deadline)?;
        if directory_index == directories.len() {
            directories = next_raw_name_batch(
                tree,
                true,
                directory_cursor.as_deref(),
                TREE_PAGE_LIMIT,
                deadline,
            )?
            .into_keys()
            .collect();
            directory_index = 0;
            let Some(last) = directories.last() else {
                return Ok(());
            };
            directory_cursor = Some(last.clone());
        }

        if non_directory_index == non_directories.len() {
            non_directories = next_raw_name_batch(
                tree,
                false,
                non_directory_cursor.as_deref(),
                TREE_PAGE_LIMIT,
                deadline,
            )?
            .into_keys()
            .collect();
            non_directory_index = 0;
            let Some(last) = non_directories.last() else {
                return Ok(());
            };
            non_directory_cursor = Some(last.clone());
        }

        match directories[directory_index].cmp(&non_directories[non_directory_index]) {
            std::cmp::Ordering::Less => directory_index += 1,
            std::cmp::Ordering::Greater => non_directory_index += 1,
            std::cmp::Ordering::Equal => {
                return Err(native_error(
                    "corrupt_repository",
                    "tree contains a duplicate entry name across kinds",
                ));
            }
        }
    }
}

fn retain_direct_tree_page(
    tree: &gix::Tree<'_>,
    total: usize,
    directory_count: usize,
    window: &TreePageWindow,
    deadline: Instant,
) -> Result<Vec<DirectTreeEntry>, NativeError> {
    let non_directory_count = total.saturating_sub(directory_count);
    let directory_start = window.start.min(directory_count);
    let directory_end = window.end.min(directory_count);
    let non_directory_start = window
        .start
        .saturating_sub(directory_count)
        .min(non_directory_count);
    let non_directory_end = window
        .end
        .saturating_sub(directory_count)
        .min(non_directory_count);
    let mut entries = retain_raw_name_window(tree, true, directory_start, directory_end, deadline)?;
    entries.extend(retain_raw_name_window(
        tree,
        false,
        non_directory_start,
        non_directory_end,
        deadline,
    )?);
    if entries.len() != window.end.saturating_sub(window.start) {
        return Err(native_error(
            "corrupt_repository",
            "tree page length disagrees with its exact count",
        ));
    }
    check_tree_history_deadline(deadline)?;
    Ok(entries)
}

fn retain_raw_name_window(
    tree: &gix::Tree<'_>,
    directories: bool,
    start: usize,
    end: usize,
    deadline: Instant,
) -> Result<Vec<DirectTreeEntry>, NativeError> {
    if start == end {
        check_tree_history_deadline(deadline)?;
        return Ok(Vec::new());
    }

    let mut cursor = None::<Vec<u8>>;
    let mut consumed = 0_usize;
    let mut retained = Vec::with_capacity(end.saturating_sub(start));

    while consumed < end {
        check_tree_history_deadline(deadline)?;
        let batch_limit = end.saturating_sub(consumed).min(TREE_PAGE_LIMIT);
        let batch =
            next_raw_name_batch(tree, directories, cursor.as_deref(), batch_limit, deadline)?;
        if batch.is_empty() {
            return Err(native_error(
                "corrupt_repository",
                "tree category count disagrees with its exact count",
            ));
        }

        let batch_len = batch.len();
        let next_cursor = batch
            .last_key_value()
            .expect("non-empty raw-name batch")
            .0
            .clone();
        for (offset, (_name, entry)) in batch.into_iter().enumerate() {
            let ordinal = consumed.saturating_add(offset);
            if (start..end).contains(&ordinal) {
                retained.push(entry);
            }
        }
        consumed = consumed
            .checked_add(batch_len)
            .ok_or_else(|| native_error("corrupt_repository", "tree page ordinal overflow"))?;
        cursor = Some(next_cursor);
    }

    check_tree_history_deadline(deadline)?;
    Ok(retained)
}

fn next_raw_name_batch(
    tree: &gix::Tree<'_>,
    directories: bool,
    cursor: Option<&[u8]>,
    limit: usize,
    deadline: Instant,
) -> Result<BTreeMap<Vec<u8>, DirectTreeEntry>, NativeError> {
    let mut previous = None;
    let mut batch = BTreeMap::<Vec<u8>, DirectTreeEntry>::new();

    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        check_tree_history_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        let filename: &[u8] = entry.filename.as_ref();
        validate_tree_entry(&mut previous, filename, entry.mode.value())?;
        if entry.mode.is_tree() != directories || cursor.is_some_and(|cursor| filename <= cursor) {
            continue;
        }

        let should_retain = batch.len() < limit
            || batch
                .last_key_value()
                .is_some_and(|(largest, _)| filename < largest.as_slice());
        if !should_retain {
            continue;
        }
        if batch.len() == limit {
            batch.pop_last();
        }
        let name = filename.to_vec();
        batch.insert(
            name.clone(),
            DirectTreeEntry {
                name,
                kind: entry_kind(entry.mode.kind()),
                mode: format!("{:06o}", entry.mode.value()),
                oid: entry.oid.to_owned(),
            },
        );
    }

    check_tree_history_deadline(deadline)?;
    Ok(batch)
}

fn retained_tree_states(
    tree: Option<&gix::Tree<'_>>,
    selected_names: &BTreeSet<Vec<u8>>,
    deadline: Instant,
) -> Result<BTreeMap<Vec<u8>, TreeEntryState>, NativeError> {
    let Some(tree) = tree else {
        check_tree_history_deadline(deadline)?;
        return Ok(BTreeMap::new());
    };
    let mut previous = None;
    let mut states = BTreeMap::new();

    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        check_tree_history_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        let filename: &[u8] = entry.filename.as_ref();
        validate_tree_entry(&mut previous, filename, entry.mode.value())?;
        if selected_names.contains(filename) {
            let previous = states.insert(
                entry.filename.to_vec(),
                TreeEntryState {
                    mode: entry.mode.value(),
                    oid: entry.oid.to_owned(),
                    is_tree: entry.mode.is_tree(),
                },
            );
            if previous.is_some() {
                return Err(native_error(
                    "corrupt_repository",
                    "tree contains a duplicate selected entry name",
                ));
            }
        }
    }

    check_tree_history_deadline(deadline)?;
    Ok(states)
}

fn validate_tree_entry(
    previous: &mut Option<(Vec<u8>, bool)>,
    name: &[u8],
    mode: u16,
) -> Result<(), NativeError> {
    let is_tree = match mode {
        0o040000 => true,
        0o100644 | 0o100755 | 0o120000 | 0o160000 => false,
        _ => {
            return Err(native_error(
                "corrupt_repository",
                "tree contains an unsupported entry mode",
            ));
        }
    };

    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(native_error(
            "corrupt_repository",
            "tree contains an unsafe entry name",
        ));
    }

    if let Some((previous_name, previous_is_tree)) = previous {
        if previous_name.as_slice() == name
            || git_tree_entry_order(previous_name, *previous_is_tree, name, is_tree)
                != std::cmp::Ordering::Less
        {
            return Err(native_error(
                "corrupt_repository",
                "tree entries are duplicate or not canonically ordered",
            ));
        }
    }
    *previous = Some((name.to_vec(), is_tree));
    Ok(())
}

fn git_tree_entry_order(
    left_name: &[u8],
    left_is_tree: bool,
    right_name: &[u8],
    right_is_tree: bool,
) -> std::cmp::Ordering {
    let common = left_name.len().min(right_name.len());
    left_name[..common]
        .cmp(&right_name[..common])
        .then_with(|| {
            let left = left_name
                .get(common)
                .copied()
                .or_else(|| left_is_tree.then_some(b'/'));
            let right = right_name
                .get(common)
                .copied()
                .or_else(|| right_is_tree.then_some(b'/'));
            left.cmp(&right)
        })
}

fn tree_page_window(total: usize, page: usize, per_page: usize) -> TreePageWindow {
    let per_page = per_page.clamp(1, TREE_PAGE_LIMIT);
    let requested_start = page.saturating_sub(1).saturating_mul(per_page);
    TreePageWindow {
        start: requested_start.min(total),
        end: requested_start.saturating_add(per_page).min(total),
    }
}

fn check_tree_history_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "scan_timeout",
            "tree history scan exceeded the five-second deadline",
        ))
    } else {
        Ok(())
    }
}

fn commit_scan_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(COMMIT_SCAN_DEADLINE.as_millis() as u64))
}

fn check_commit_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "scan_timeout",
            "commit scan exceeded the five-second deadline",
        ))
    } else {
        Ok(())
    }
}

fn walk_commit_graph(
    repo: &gix::Repository,
    snapshot_oid: &str,
    deadline: Instant,
) -> Result<OrderedCommitGraph, NativeError> {
    walk_commit_graph_with(snapshot_oid, deadline, |oid, position| {
        load_commit_node(repo, oid, position, deadline)
    })
}

fn walk_comparison_commit_graph(
    repo: &gix::Repository,
    snapshot_oid: &str,
    deadline: Instant,
    budget: &mut ComparisonCommitBudget,
) -> Result<OrderedCommitGraph, NativeError> {
    walk_commit_graph_with(snapshot_oid, deadline, |oid, position| {
        load_comparison_commit_node(repo, oid, position, deadline, budget)
    })
}

fn walk_commit_graph_with(
    snapshot_oid: &str,
    deadline: Instant,
    mut load_node: impl FnMut(gix_hash::ObjectId, CommitPosition) -> Result<CommitNode, NativeError>,
) -> Result<OrderedCommitGraph, NativeError> {
    check_commit_deadline(deadline)?;
    let tip = gix_hash::ObjectId::from_hex(snapshot_oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let mut pending = vec![tip];
    let mut visited = BTreeSet::new();
    let mut nodes = BTreeMap::new();
    let mut child_counts = BTreeMap::<gix_hash::ObjectId, usize>::new();

    while let Some(oid) = pending.pop() {
        check_commit_deadline(deadline)?;
        if !visited.insert(oid) {
            continue;
        }

        let position = if oid == tip {
            CommitPosition::Tip
        } else {
            CommitPosition::Ancestor
        };
        let node = load_node(oid, position)?;
        child_counts.entry(oid).or_default();

        for parent in &node.parents {
            check_commit_deadline(deadline)?;
            let child_count = child_counts.entry(*parent).or_default();
            *child_count = child_count.checked_add(1).ok_or_else(|| {
                native_error("corrupt_repository", "commit graph child count overflow")
            })?;
            pending.push(*parent);
        }

        nodes.insert(oid, node);
    }

    let mut eligible = BTreeSet::new();
    for (oid, node) in &nodes {
        check_commit_deadline(deadline)?;
        if child_counts.get(oid).copied().unwrap_or_default() == 0 {
            eligible.insert((Reverse(node.committer_time), *oid));
        }
    }

    let mut ordered = Vec::with_capacity(nodes.len());
    while let Some((Reverse(_committer_time), oid)) = eligible.pop_first() {
        check_commit_deadline(deadline)?;
        ordered.push(oid);

        for parent in &nodes
            .get(&oid)
            .expect("eligible commit must be present in the loaded graph")
            .parents
        {
            check_commit_deadline(deadline)?;
            let child_count = child_counts.get_mut(parent).ok_or_else(|| {
                native_error("corrupt_repository", "commit graph parent is missing")
            })?;
            *child_count = child_count.checked_sub(1).ok_or_else(|| {
                native_error("corrupt_repository", "invalid commit graph child count")
            })?;

            if *child_count == 0 {
                let parent_node = nodes.get(parent).ok_or_else(|| {
                    native_error("corrupt_repository", "commit graph parent is missing")
                })?;
                eligible.insert((Reverse(parent_node.committer_time), *parent));
            }
        }
    }

    check_commit_deadline(deadline)?;
    if ordered.len() != nodes.len() {
        return Err(native_error(
            "corrupt_repository",
            "commit graph is not acyclic",
        ));
    }

    Ok(OrderedCommitGraph {
        tip,
        ordered,
        nodes,
    })
}

fn load_comparison_commit_node(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    position: CommitPosition,
    deadline: Instant,
    budget: &mut ComparisonCommitBudget,
) -> Result<CommitNode, NativeError> {
    check_commit_deadline(deadline)?;
    git_data::preflight_object(
        repo,
        oid,
        gix_object::Kind::Commit,
        &mut budget.decoded,
        deadline,
    )?;
    let commit = find_graph_commit(repo, oid, position)?;

    if budget.seen_commits.insert(oid) {
        if budget.seen_commits.len() > budget.commit_limit {
            return Err(native_error(
                "commit_limit",
                "comparison commit traversal exceeded its commit limit",
            ));
        }
        budget.decoded.charge(
            oid,
            commit.data.len(),
            "comparison commit traversal exceeded its decoded-byte limit",
        )?;
    }

    decode_commit_node(&commit, deadline)
}

fn load_commit_node(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    position: CommitPosition,
    deadline: Instant,
) -> Result<CommitNode, NativeError> {
    check_commit_deadline(deadline)?;
    let commit = find_graph_commit(repo, oid, position)?;
    check_commit_deadline(deadline)?;
    decode_commit_node(&commit, deadline)
}

fn decode_commit_node(
    commit: &gix::Commit<'_>,
    deadline: Instant,
) -> Result<CommitNode, NativeError> {
    let decoded = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let author = decoded
        .author()
        .map_err(|error| native_error("corrupt_repository", error))?;
    author
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer = decoded
        .committer()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer_time = committer
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?
        .seconds;
    let tree = decoded.tree();
    let parents = decoded.parents().collect();
    check_commit_deadline(deadline)?;

    Ok(CommitNode {
        tree,
        parents,
        committer_time,
    })
}

fn find_graph_commit<'repo>(
    repo: &'repo gix::Repository,
    oid: gix_hash::ObjectId,
    position: CommitPosition,
) -> Result<gix::Commit<'repo>, NativeError> {
    let missing_kind = match position {
        CommitPosition::Tip => "commit_not_found",
        CommitPosition::Ancestor => "corrupt_repository",
    };

    let object = match repo.find_object(oid) {
        Ok(object) => object,
        Err(error @ gix_object::find::existing::Error::NotFound { .. }) => {
            return Err(native_error(missing_kind, error));
        }
        Err(gix_object::find::existing::Error::Find(error)) => {
            let kind = if error_chain_contains_storage_io(error.as_ref()) {
                "storage_unavailable"
            } else {
                "corrupt_repository"
            };
            return Err(native_error(kind, error));
        }
    };

    object
        .try_into_commit()
        .map_err(|error| native_error(missing_kind, error))
}

fn hydrate_commit(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    deadline: Instant,
) -> Result<NativeCommit, NativeError> {
    hydrate_range_commit(repo, oid, deadline).map(|(commit, _)| commit)
}

fn hydrate_range_commit(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    deadline: Instant,
) -> Result<NativeRangeCommit, NativeError> {
    check_commit_deadline(deadline)?;
    let commit = find_graph_commit(repo, oid, CommitPosition::Ancestor)?;
    check_commit_deadline(deadline)?;
    let decoded = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?;
    check_commit_deadline(deadline)?;
    let author = decoded
        .author()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let author_time = author
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer = decoded
        .committer()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer_time = committer
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let message = decoded.message.to_string();
    let title = message.lines().next().unwrap_or_default().to_string();
    let parents = decoded.parents().map(|parent| parent.to_string()).collect();
    let commit = (
        oid.to_string(),
        title,
        message,
        (
            author.name.to_string(),
            author.email.to_string(),
            author_time.seconds,
        ),
        (
            committer.name.to_string(),
            committer.email.to_string(),
            committer_time.seconds,
        ),
        parents,
    );
    check_commit_deadline(deadline)?;

    Ok((commit, decoded.tree().to_string()))
}

fn hydrate_tree_commit(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    deadline: Instant,
) -> Result<NativeTreeCommit, NativeError> {
    check_tree_history_deadline(deadline)?;
    let commit = find_graph_commit(repo, oid, CommitPosition::Ancestor)?;
    check_tree_history_deadline(deadline)?;
    let decoded = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let author = decoded
        .author()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let author_time = author
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let title = decoded
        .message
        .lines()
        .next()
        .unwrap_or_default()
        .as_bstr()
        .to_string();
    let result = (
        oid.to_string(),
        title,
        author.name.to_string(),
        author_time.seconds,
    );
    check_tree_history_deadline(deadline)?;
    Ok(result)
}

fn commit_page_window(total: usize, page: usize, per_page: usize) -> CommitPageWindow {
    let per_page = per_page.clamp(1, COMMIT_PAGE_LIMIT);
    let total_pages = if total == 0 {
        1
    } else {
        total.saturating_add(per_page - 1) / per_page
    };
    let requested_start = page.saturating_sub(1).saturating_mul(per_page);
    let start = requested_start.min(total);
    let end = requested_start.saturating_add(per_page).min(total);

    CommitPageWindow {
        start,
        end,
        total_pages,
    }
}

#[rustler::nif(schedule = "DirtyIo")]
fn commit_history(
    path: String,
    rev: String,
    limit: usize,
) -> Result<Vec<NativeCommit>, NativeError> {
    let repo = open_bare_repository(&path)?;
    let tip = resolve_ref_commit(&repo, &rev)?;
    let limit = limit.clamp(1, 200);
    let mut commits = Vec::new();
    let walk = repo
        .rev_walk([tip.id().detach()])
        .all()
        .map_err(|error| native_error("corrupt_repository", error))?;

    for info in walk.take(limit) {
        let commit = info
            .map_err(|error| native_error("corrupt_repository", error))?
            .object()
            .map_err(|error| native_error("corrupt_repository", error))?;
        commits.push(commit_to_tuple(&commit)?);
    }

    Ok(commits)
}

#[rustler::nif(schedule = "DirtyIo")]
fn commit(path: String, oid: String) -> Result<NativeCommit, NativeError> {
    let repo = open_bare_repository(&path)?;
    let commit = resolve_commit_oid(&repo, &oid)?;
    commit_to_tuple(&commit)
}

#[rustler::nif(schedule = "DirtyIo")]
fn read_tree(
    path: String,
    rev: String,
    tree_path: String,
) -> Result<Vec<NativeTreeEntry>, NativeError> {
    let repo = open_bare_repository(&path)?;
    let relative_path = safe_relative_path(&tree_path)?;
    let root = resolve_ref_commit(&repo, &rev)?
        .tree()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let tree = tree_at_path(root, &relative_path)?;
    let mut entries = Vec::new();

    for entry in tree.iter() {
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        entries.push((
            entry.filename().to_string(),
            entry_kind(entry.kind()).to_string(),
            entry.mode().as_str().to_string(),
            entry.object_id().to_string(),
        ));
    }

    entries.sort_by(|left, right| {
        let left_is_tree = left.1 == "tree";
        let right_is_tree = right.1 == "tree";
        right_is_tree
            .cmp(&left_is_tree)
            .then_with(|| left.0.cmp(&right.0))
    });

    Ok(entries)
}

#[rustler::nif(schedule = "DirtyIo")]
fn blob_metadata(
    path: String,
    snapshot_oid: String,
    blob_path: Vec<u8>,
) -> Result<NativeBlobMetadata, NativeError> {
    let repo = open_physical_bare_repository(&path)?;
    let components = safe_git_path_components(&blob_path)?;
    let (name, parent_components) = components
        .split_last()
        .ok_or_else(|| native_error("path_not_found", "path does not point to a blob"))?;
    let root_tree = blob_snapshot_tree(&repo, &snapshot_oid)?;
    let mut tree = load_blob_tree(&repo, root_tree)?;

    for component in parent_components {
        let entry = find_blob_tree_entry(&tree, component)?
            .ok_or_else(|| native_error("path_not_found", "blob path was not found"))?;
        if !entry.is_tree {
            return Err(native_error(
                "path_not_found",
                "blob path traverses a non-tree entry",
            ));
        }
        tree = load_blob_tree(&repo, entry.oid)?;
    }

    let entry = find_blob_tree_entry(&tree, name)?
        .ok_or_else(|| native_error("path_not_found", "blob path was not found"))?;
    if !matches!(entry.mode, 0o100644 | 0o100755 | 0o120000) {
        return Err(native_error(
            "path_not_found",
            "path does not point to a blob",
        ));
    }

    let metadata =
        bounded_blob::read_blob_metadata(&repo, entry.oid).map_err(bounded_blob_native_error)?;
    if metadata.kind != gix_object::Kind::Blob {
        return Err(native_error(
            "corrupt_repository",
            "blob-mode tree entry does not identify a blob object",
        ));
    }

    Ok((name.to_vec(), entry.oid.to_string(), metadata.size))
}

#[rustler::nif(schedule = "DirtyIo")]
fn read_blob_prefix<'env>(
    env: rustler::Env<'env>,
    path: String,
    oid: String,
    expected_size: u64,
    limit: usize,
) -> Result<NativeBlobBody<'env>, NativeError> {
    let repo = open_physical_bare_repository(&path)?;
    let oid = verified_blob_oid(&oid)?;
    let prefix = bounded_blob::read_verified_prefix(
        &repo,
        oid,
        expected_size,
        limit.clamp(1, INLINE_BLOB_LIMIT),
    )
    .map_err(bounded_blob_native_error)?;
    blob_body_to_native(env, prefix)
}

#[rustler::nif(schedule = "DirtyIo")]
fn read_blob_complete<'env>(
    env: rustler::Env<'env>,
    path: String,
    oid: String,
    expected_size: u64,
) -> Result<NativeBlobBody<'env>, NativeError> {
    if expected_size > COMPLETE_BLOB_LIMIT {
        return Err(native_error(
            "blob_too_large",
            "blob exceeds the complete-read limit",
        ));
    }
    let read_limit = usize::try_from(expected_size)
        .map_err(|_| native_error("blob_too_large", "blob size does not fit this platform"))?;
    let repo = open_physical_bare_repository(&path)?;
    let oid = verified_blob_oid(&oid)?;
    let complete = bounded_blob::read_verified_prefix(&repo, oid, expected_size, read_limit)
        .map_err(bounded_blob_native_error)?;
    if complete.truncated || complete.data.len() as u64 != expected_size {
        return Err(native_error(
            "corrupt_repository",
            "complete blob read did not return the declared body",
        ));
    }
    blob_body_to_native(env, complete)
}

fn blob_snapshot_tree(
    repo: &gix::Repository,
    snapshot_oid: &str,
) -> Result<gix_hash::ObjectId, NativeError> {
    let oid = gix_hash::ObjectId::from_hex(snapshot_oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let commit = find_graph_commit(repo, oid, CommitPosition::Tip)?;
    let decoded = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?;
    Ok(decoded.tree())
}

fn load_blob_tree<'repo>(
    repo: &'repo gix::Repository,
    oid: gix_hash::ObjectId,
) -> Result<gix::Tree<'repo>, NativeError> {
    let object = match repo.find_object(oid) {
        Ok(object) => object,
        Err(error @ gix_object::find::existing::Error::NotFound { .. }) => {
            return Err(native_error("corrupt_repository", error));
        }
        Err(gix_object::find::existing::Error::Find(error)) => {
            let kind = if error_chain_contains_storage_io(error.as_ref()) {
                "storage_unavailable"
            } else {
                "corrupt_repository"
            };
            return Err(native_error(kind, error));
        }
    };
    object
        .try_into_tree()
        .map_err(|error| native_error("corrupt_repository", error))
}

fn find_blob_tree_entry(
    tree: &gix::Tree<'_>,
    name: &[u8],
) -> Result<Option<TreeEntryState>, NativeError> {
    let mut previous = None;
    let mut found = None;

    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        let filename: &[u8] = entry.filename.as_ref();
        validate_tree_entry(&mut previous, filename, entry.mode.value())?;
        if filename == name {
            let state = TreeEntryState {
                mode: entry.mode.value(),
                oid: entry.oid.to_owned(),
                is_tree: entry.mode.is_tree(),
            };
            if found.replace(state).is_some() {
                return Err(native_error(
                    "corrupt_repository",
                    "tree contains a duplicate selected entry name",
                ));
            }
        }
    }

    Ok(found)
}

fn verified_blob_oid(oid: &str) -> Result<gix_hash::ObjectId, NativeError> {
    gix_hash::ObjectId::from_hex(oid.as_bytes())
        .map_err(|error| native_error("corrupt_repository", error))
}

fn blob_body_to_native<'env>(
    env: rustler::Env<'env>,
    body: bounded_blob::PrefixBlob,
) -> Result<NativeBlobBody<'env>, NativeError> {
    let binary_state = body.data.contains(&0);
    let mut binary = rustler::OwnedBinary::new(body.data.len()).ok_or_else(|| {
        native_error(
            "storage_unavailable",
            "unable to allocate the requested blob binary",
        )
    })?;
    binary.as_mut_slice().copy_from_slice(&body.data);

    Ok((body.size, binary.release(env), body.truncated, binary_state))
}

#[rustler::nif(schedule = "DirtyIo")]
fn diff_commit(
    path: String,
    oid: String,
    limit: usize,
    deadline_ms: u64,
) -> Result<NativeCommitDiff, NativeError> {
    let deadline = Instant::now() + diff_scan_duration(deadline_ms);
    check_diff_deadline(deadline)?;
    let repo = open_physical_bare_repository(&path)?;
    let commit_oid = gix_hash::ObjectId::from_hex(oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let commit = find_graph_commit(&repo, commit_oid, CommitPosition::Tip)?;
    let decoded = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let new_tree_oid = decoded.tree();
    let first_parent = decoded.parents().next();
    drop(decoded);
    drop(commit);
    check_diff_deadline(deadline)?;

    let new_tree = load_diff_tree(&repo, new_tree_oid, deadline)?;
    let old_tree = match first_parent {
        Some(parent_oid) => {
            let parent = find_graph_commit(&repo, parent_oid, CommitPosition::Ancestor)?;
            let parent_tree_oid = parent
                .decode()
                .map_err(|error| native_error("corrupt_repository", error))?
                .tree();
            load_diff_tree(&repo, parent_tree_oid, deadline)?
        }
        None => repo.empty_tree(),
    };

    diff_trees(&repo, old_tree, new_tree, limit, deadline, None)
}

#[rustler::nif(schedule = "DirtyIo")]
fn diff_between(
    path: String,
    base_oid: String,
    head_oid: String,
    page: String,
    per_page: usize,
    limit: usize,
    tree_entry_limit: usize,
    file_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> Result<NativeComparisonDiff, NativeError> {
    diff_between_impl(
        &path,
        &base_oid,
        &head_oid,
        &page,
        per_page,
        limit,
        tree_entry_limit,
        file_limit,
        byte_limit,
        deadline_ms,
    )
}

fn diff_between_impl(
    path: &str,
    base_oid: &str,
    head_oid: &str,
    page: &str,
    per_page: usize,
    limit: usize,
    tree_entry_limit: usize,
    file_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> Result<NativeComparisonDiff, NativeError> {
    let page = comparison_page(page)?;
    let deadline = Instant::now() + diff_scan_duration(deadline_ms);
    check_diff_deadline(deadline)?;
    let repo = open_physical_bare_repository(path)?;
    let mut budget = ComparisonDiffBudget::new(tree_entry_limit, file_limit, byte_limit);
    let base_tree = diff_commit_tree(&repo, base_oid, deadline, &mut budget)?;
    let head_tree = diff_commit_tree(&repo, head_oid, deadline, &mut budget)?;
    let (mut files, _patch, truncated, changed_files, additions, deletions) = diff_trees(
        &repo,
        base_tree,
        head_tree,
        limit,
        deadline,
        Some(&mut budget),
    )?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let window = diff_page_window(files.len(), page, per_page);
    let files = files
        .into_iter()
        .skip(window.start)
        .take(window.end.saturating_sub(window.start))
        .collect();
    check_diff_deadline(deadline)?;
    Ok((files, truncated, changed_files, additions, deletions))
}

fn diff_commit_tree<'repo>(
    repo: &'repo gix::Repository,
    oid: &str,
    deadline: Instant,
    budget: &mut ComparisonDiffBudget,
) -> Result<gix::Tree<'repo>, NativeError> {
    check_diff_deadline(deadline)?;
    let commit_oid = gix_hash::ObjectId::from_hex(oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let commit = find_graph_commit(repo, commit_oid, CommitPosition::Tip)?;
    budget.decoded.charge(
        commit_oid,
        commit.data.len(),
        "comparison diff exceeded its decoded-byte limit",
    )?;
    let tree_oid = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?
        .tree();
    load_diff_tree(repo, tree_oid, deadline)
}

fn diff_trees(
    repo: &gix::Repository,
    old_tree: gix::Tree<'_>,
    new_tree: gix::Tree<'_>,
    limit: usize,
    deadline: Instant,
    mut budget: Option<&mut ComparisonDiffBudget>,
) -> Result<NativeCommitDiff, NativeError> {
    if let Some(budget) = budget.as_deref_mut() {
        validate_comparison_diff_tree(repo, &new_tree, deadline, budget)?;
        validate_comparison_diff_tree(repo, &old_tree, deadline, budget)?;
    } else {
        validate_diff_tree(repo, &new_tree, deadline)?;
        validate_diff_tree(repo, &old_tree, deadline)?;
    }

    let mut changes = old_tree.changes().map_err(diff_read_error)?;
    changes.options(|options| {
        options.track_path().track_rewrites(None);
    });
    let mut blob_cache = repo
        .diff_resource_cache(
            gix::diff::blob::pipeline::Mode::ToGit,
            gix::diff::blob::pipeline::WorktreeRoots::default(),
        )
        .map_err(diff_read_error)?;
    blob_cache
        .options
        .skip_internal_diff_if_external_is_configured = false;

    let mut source = RetainedDiffSource::new(limit.clamp(1, DIFF_SOURCE_LIMIT));
    let mut files = Vec::with_capacity(DIFF_FILE_LIMIT);
    let mut changed_files = 0_u64;
    let mut additions = 0_u64;
    let mut deletions = 0_u64;
    let mut callback_error = None;

    let walk_result = changes.for_each_to_obtain_tree(&new_tree, |change| {
        let result = process_diff_change(
            change,
            repo,
            &mut blob_cache,
            &mut source,
            &mut files,
            &mut changed_files,
            &mut additions,
            &mut deletions,
            deadline,
            &mut budget,
        );
        blob_cache.clear_resource_cache();

        match result {
            Ok(()) => Ok::<_, std::convert::Infallible>(std::ops::ControlFlow::Continue(())),
            Err(error) => {
                callback_error = Some(error);
                Ok(std::ops::ControlFlow::Break(()))
            }
        }
    });

    if let Some(error) = callback_error {
        return Err(error);
    }
    walk_result.map_err(diff_read_error)?;
    check_diff_deadline(deadline)?;

    Ok((
        files,
        source.patch,
        source.truncated,
        changed_files,
        additions,
        deletions,
    ))
}

fn commit_range_page_window(total: usize, page: usize, per_page: usize) -> CommitPageWindow {
    commit_page_window(total, page, per_page)
}

fn comparison_page(page: &str) -> Result<usize, NativeError> {
    let page = page.parse::<usize>().unwrap_or(usize::MAX);
    if page == 0 {
        Err(native_error(
            "invalid_input",
            "comparison page must be positive",
        ))
    } else {
        Ok(page)
    }
}

fn comparison_commit_limit(limit: usize) -> usize {
    limit.min(COMPARISON_COMMIT_LIMIT)
}

fn comparison_tree_entry_limit(limit: usize) -> usize {
    limit.min(COMPARISON_TREE_ENTRY_LIMIT)
}

fn comparison_file_limit(limit: usize) -> usize {
    limit.min(COMPARISON_FILE_LIMIT)
}

fn comparison_byte_limit(limit: u64) -> u64 {
    limit.min(COMPARISON_BYTE_LIMIT)
}

fn diff_page_window(total: usize, page: usize, per_page: usize) -> TreePageWindow {
    tree_page_window(total, page, per_page.clamp(1, DIFF_FILE_PAGE_LIMIT))
}

#[rustler::nif(schedule = "DirtyIo")]
fn search_tree(
    path: String,
    snapshot_oid: String,
    query: Vec<u8>,
    scope: String,
    file_limit: u64,
    byte_limit: u64,
    result_limit: usize,
    deadline_ms: u64,
) -> Result<NativeSearchResults, NativeError> {
    let scope = match scope.as_str() {
        "path" => SearchScope::Path,
        "content" => SearchScope::Content,
        _ => {
            return Err(native_error(
                "corrupt_repository",
                "search scope must be path or content",
            ));
        }
    };
    let file_limit = file_limit.min(SEARCH_FILE_LIMIT);
    let byte_limit = search_byte_limit(byte_limit);
    let result_limit = result_limit.min(SEARCH_RESULT_LIMIT);
    let deadline = Instant::now() + search_scan_duration(deadline_ms);
    let repo = open_physical_bare_repository(&path)?;
    let commit_oid = gix_hash::ObjectId::from_hex(snapshot_oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let commit = find_graph_commit(&repo, commit_oid, CommitPosition::Tip)?;
    let actual_commit =
        gix_object::compute_hash(repo.object_hash(), gix_object::Kind::Commit, &commit.data)
            .map_err(|error| native_error("corrupt_repository", error))?;
    if actual_commit != commit.id {
        return Err(native_error(
            "corrupt_repository",
            format_args!(
                "commit checksum mismatch: expected {}, computed {actual_commit}",
                commit.id
            ),
        ));
    }
    let tree_oid = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?
        .tree();
    drop(commit);

    let root = load_search_tree_frame(&repo, tree_oid, Vec::new())?;
    let mut frames = vec![root];
    let query_lower = query.as_slice().to_lowercase();
    let mut results = Vec::with_capacity(result_limit);
    let mut files_scanned = 0_u64;
    let mut bytes_scanned = 0_u64;
    let mut content_exhausted = false;
    let mut stops = SearchStopFlags::default();

    'search: while let Some((entry, full_path)) = next_search_entry(&mut frames)? {
        if Instant::now() >= deadline {
            stops.deadline = true;
            break;
        }

        match entry.mode {
            0o040000 => {
                let frame = load_search_tree_frame(&repo, entry.oid, full_path)?;
                frames.push(frame);
                if Instant::now() >= deadline {
                    stops.deadline = true;
                    break;
                }
            }
            0o100644 | 0o100755 | 0o120000 => {
                if files_scanned >= file_limit {
                    stops.file_limit = true;
                    break;
                }
                files_scanned = files_scanned.checked_add(1).ok_or_else(|| {
                    native_error("corrupt_repository", "search file count overflow")
                })?;

                match scope {
                    SearchScope::Path => {
                        if contains_lowered_literal(&full_path, &query_lower) {
                            retain_search_result(
                                &mut results,
                                result_limit,
                                (full_path, None, None),
                                &mut stops,
                            );
                        }
                        if Instant::now() >= deadline {
                            stops.deadline = true;
                            break;
                        }
                    }
                    SearchScope::Content => {
                        if content_exhausted {
                            continue;
                        }
                        let metadata = bounded_blob::read_blob_metadata(&repo, entry.oid)
                            .map_err(bounded_blob_native_error)?;
                        if Instant::now() >= deadline {
                            stops.deadline = true;
                            break;
                        }
                        if metadata.size > SEARCH_BLOB_LIMIT {
                            continue;
                        }
                        let next_bytes =
                            bytes_scanned.checked_add(metadata.size).ok_or_else(|| {
                                native_error("corrupt_repository", "search byte count overflow")
                            })?;
                        if next_bytes > byte_limit {
                            stops.byte_limit = true;
                            content_exhausted = true;
                            continue;
                        }

                        let body_limit = usize::try_from(metadata.size).map_err(|_| {
                            native_error(
                                "corrupt_repository",
                                "eligible blob size does not fit usize",
                            )
                        })?;
                        let body = bounded_blob::read_verified_prefix(
                            &repo,
                            entry.oid,
                            metadata.size,
                            body_limit,
                        )
                        .map_err(bounded_blob_native_error)?;
                        if body.truncated || body.data.len() as u64 != metadata.size {
                            return Err(native_error(
                                "corrupt_repository",
                                "search body read did not return the complete declared blob",
                            ));
                        }
                        bytes_scanned = next_bytes;
                        if Instant::now() >= deadline {
                            stops.deadline = true;
                            break;
                        }
                        if retain_content_matches(
                            &full_path,
                            &body.data,
                            &query_lower,
                            result_limit,
                            &mut results,
                            &mut stops,
                            deadline,
                        ) {
                            break 'search;
                        }
                    }
                }
            }
            0o160000 => {}
            _ => unreachable!("tree modes are validated before traversal"),
        }
    }

    Ok((
        results,
        files_scanned,
        bytes_scanned,
        ordered_search_reasons(&stops),
    ))
}

#[derive(Clone, Copy)]
enum SearchScope {
    Path,
    Content,
}

fn load_search_tree_frame(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    prefix: Vec<u8>,
) -> Result<SearchTreeFrame, NativeError> {
    let mut tree = load_blob_tree(repo, oid)?;
    let actual = gix_object::compute_hash(repo.object_hash(), gix_object::Kind::Tree, &tree.data)
        .map_err(|error| native_error("corrupt_repository", error))?;
    if actual != tree.id {
        return Err(native_error(
            "corrupt_repository",
            format_args!(
                "tree checksum mismatch: expected {}, computed {actual}",
                tree.id
            ),
        ));
    }

    let hash_kind = tree.id.kind();
    let data = std::mem::take(&mut tree.data);
    Ok(SearchTreeFrame {
        prefix,
        data,
        hash_kind,
        offset: 0,
        previous: None,
    })
}

fn next_search_entry(
    frames: &mut Vec<SearchTreeFrame>,
) -> Result<Option<(SearchTreeEntry, Vec<u8>)>, NativeError> {
    loop {
        let Some(frame) = frames.last_mut() else {
            return Ok(None);
        };
        if frame.offset == frame.data.len() {
            frames.pop();
            continue;
        }

        let remaining = &frame.data[frame.offset..];
        let mut entries = gix_object::TreeRefIter::from_bytes(remaining, frame.hash_kind);
        let entry = entries
            .next()
            .ok_or_else(|| native_error("corrupt_repository", "tree entry is missing"))?
            .map_err(|error| native_error("corrupt_repository", error))?;
        let consumed = entries.offset_to_next_entry(remaining);
        if consumed == 0 {
            return Err(native_error(
                "corrupt_repository",
                "tree parser made no progress",
            ));
        }
        frame.offset = frame
            .offset
            .checked_add(consumed)
            .ok_or_else(|| native_error("corrupt_repository", "tree traversal offset overflow"))?;
        let name = entry.filename.to_vec();
        validate_tree_entry(&mut frame.previous, &name, entry.mode.value())?;
        let entry = SearchTreeEntry {
            name,
            mode: entry.mode.value(),
            oid: entry.oid.to_owned(),
        };
        let mut full_path = Vec::with_capacity(
            frame.prefix.len() + usize::from(!frame.prefix.is_empty()) + entry.name.len(),
        );
        full_path.extend_from_slice(&frame.prefix);
        if !frame.prefix.is_empty() {
            full_path.push(b'/');
        }
        full_path.extend_from_slice(&entry.name);
        return Ok(Some((entry, full_path)));
    }
}

fn contains_lowered_literal(value: &[u8], lowered_query: &[u8]) -> bool {
    if lowered_query.is_empty() {
        return true;
    }
    value
        .to_lowercase()
        .windows(lowered_query.len())
        .any(|window| window == lowered_query)
}

fn retain_content_matches(
    path: &[u8],
    data: &[u8],
    lowered_query: &[u8],
    result_limit: usize,
    results: &mut Vec<NativeSearchResult>,
    stops: &mut SearchStopFlags,
    deadline: Instant,
) -> bool {
    if data.contains(&0) {
        return search_deadline_reached(stops, deadline);
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return search_deadline_reached(stops, deadline);
    };

    for (index, line) in text.lines().enumerate() {
        if Instant::now() >= deadline {
            stops.deadline = true;
            return true;
        }
        if !contains_lowered_literal(line.as_bytes(), lowered_query) {
            continue;
        }
        let line_number = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        let snippet = line.chars().take(SEARCH_SNIPPET_LIMIT).collect::<String>();
        retain_search_result(
            results,
            result_limit,
            (path.to_vec(), Some(line_number), Some(snippet.into_bytes())),
            stops,
        );
    }
    search_deadline_reached(stops, deadline)
}

fn search_deadline_reached(stops: &mut SearchStopFlags, deadline: Instant) -> bool {
    let reached = Instant::now() >= deadline;
    stops.deadline |= reached;
    reached
}

fn retain_search_result(
    results: &mut Vec<NativeSearchResult>,
    result_limit: usize,
    result: NativeSearchResult,
    stops: &mut SearchStopFlags,
) {
    if results.len() < result_limit {
        results.push(result);
    } else {
        stops.result_limit = true;
    }
}

fn ordered_search_reasons(stops: &SearchStopFlags) -> Vec<String> {
    [
        (stops.file_limit, "file_limit"),
        (stops.byte_limit, "byte_limit"),
        (stops.deadline, "deadline"),
        (stops.result_limit, "result_limit"),
    ]
    .into_iter()
    .filter_map(|(stopped, reason)| stopped.then(|| reason.to_string()))
    .collect()
}

fn search_scan_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(SEARCH_SCAN_DEADLINE.as_millis() as u64))
}

fn search_byte_limit(byte_limit: u64) -> u64 {
    byte_limit.min(SEARCH_BYTE_LIMIT)
}

#[rustler::nif(schedule = "DirtyIo")]
fn repository_analysis(
    path: String,
    snapshot_oid: String,
    file_limit: u64,
    byte_limit: u64,
    deadline_ms: u64,
) -> Result<NativeRepositoryAnalysis, NativeError> {
    let file_limit = analysis_file_limit(file_limit);
    let byte_limit = analysis_byte_limit(byte_limit);
    let deadline = Instant::now() + analysis_scan_duration(deadline_ms);
    let repo = open_physical_bare_repository(&path)?;
    let stop_policy: Rc<RefCell<dyn FnMut(u64) -> bool>> =
        Rc::new(RefCell::new(move |_| Instant::now() >= deadline));
    let _ = (stop_policy.borrow_mut())(0);
    let tree_oid = verified_analysis_snapshot_tree(&repo, &snapshot_oid)?;
    let _ = (stop_policy.borrow_mut())(0);
    repository_analysis_from_tree(&repo, tree_oid, file_limit, byte_limit, stop_policy)
}

fn repository_analysis_from_tree(
    repo: &gix::Repository,
    tree_oid: gix_hash::ObjectId,
    file_limit: u64,
    byte_limit: u64,
    stop_policy: Rc<RefCell<dyn FnMut(u64) -> bool>>,
) -> Result<NativeRepositoryAnalysis, NativeError> {
    let stopped_before_root = (stop_policy.borrow_mut())(0);
    let root = load_search_tree_frame(repo, tree_oid, Vec::new())?;
    let stopped_after_root = (stop_policy.borrow_mut())(0);
    let root_is_empty = root.data.is_empty();
    let mut frames = vec![root];
    let mut languages = BTreeMap::<&'static str, u64>::new();
    let mut total_bytes = 0_u64;
    let mut files_scanned = 0_u64;
    let mut bytes_scanned = 0_u64;
    let mut truncated = !root_is_empty && (stopped_before_root || stopped_after_root);
    let mut verified_blobs = HashMap::<gix_hash::ObjectId, (u64, VerifiedBlobContent)>::new();

    while !truncated {
        let Some((entry, full_path)) = next_search_entry(&mut frames)? else {
            break;
        };
        if (stop_policy.borrow_mut())(0) {
            truncated = true;
            break;
        }

        match entry.mode {
            0o040000 => {
                let child = load_search_tree_frame(repo, entry.oid, full_path)?;
                if (stop_policy.borrow_mut())(0) {
                    truncated = true;
                    break;
                }
                frames.push(child);
            }
            0o100644 | 0o100755 | 0o120000 => {
                if files_scanned >= file_limit {
                    truncated = true;
                    break;
                }
                let remaining = byte_limit.checked_sub(bytes_scanned).ok_or_else(|| {
                    native_error(
                        "corrupt_repository",
                        "analysis byte counter exceeded its bounded limit",
                    )
                })?;
                if let Some((size, content)) = verified_blobs.get(&entry.oid).copied() {
                    if size > remaining {
                        truncated = true;
                        break;
                    }
                    record_completed_analysis_blob(
                        &mut languages,
                        &mut total_bytes,
                        &mut files_scanned,
                        &mut bytes_scanned,
                        &full_path,
                        size,
                        content,
                    )?;
                    continue;
                }

                let mut scanner = LanguageScanner::new();
                let active_blob_bytes = Rc::new(Cell::new(0_u64));
                let outcome = {
                    let visitor_bytes = Rc::clone(&active_blob_bytes);
                    let mut visitor = |chunk: &[u8]| {
                        scanner.push(chunk);
                        visitor_bytes.set(visitor_bytes.get().saturating_add(chunk.len() as u64));
                    };
                    let stop_bytes = Rc::clone(&active_blob_bytes);
                    let blob_stop_policy = Rc::clone(&stop_policy);
                    bounded_blob::visit_verified_blob(
                        repo,
                        entry.oid,
                        remaining,
                        move || (blob_stop_policy.borrow_mut())(stop_bytes.get()),
                        &mut visitor,
                    )
                    .map_err(bounded_blob_native_error)?
                };

                match outcome {
                    bounded_blob::VisitOutcome::Complete { size } => {
                        let content = scanner.finish();
                        verified_blobs.insert(entry.oid, (size, content));
                        record_completed_analysis_blob(
                            &mut languages,
                            &mut total_bytes,
                            &mut files_scanned,
                            &mut bytes_scanned,
                            &full_path,
                            size,
                            content,
                        )?;
                    }
                    bounded_blob::VisitOutcome::TooLarge { .. } => {
                        truncated = true;
                        break;
                    }
                    bounded_blob::VisitOutcome::Stopped { bytes, started } => {
                        if started {
                            files_scanned = files_scanned.checked_add(1).ok_or_else(|| {
                                native_error("corrupt_repository", "analysis file count overflow")
                            })?;
                            bytes_scanned = bytes_scanned.checked_add(bytes).ok_or_else(|| {
                                native_error("corrupt_repository", "analysis byte count overflow")
                            })?;
                        }
                        truncated = true;
                        break;
                    }
                }
            }
            0o160000 => {}
            _ => unreachable!("tree modes are validated before traversal"),
        }
    }

    let mut languages = languages
        .into_iter()
        .map(|(language, bytes)| (language.to_string(), bytes))
        .collect::<Vec<_>>();
    languages.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));

    Ok((
        languages,
        total_bytes,
        files_scanned,
        bytes_scanned,
        truncated,
    ))
}

fn record_completed_analysis_blob(
    languages: &mut BTreeMap<&'static str, u64>,
    total_bytes: &mut u64,
    files_scanned: &mut u64,
    bytes_scanned: &mut u64,
    path: &[u8],
    size: u64,
    content: VerifiedBlobContent,
) -> Result<(), NativeError> {
    *files_scanned = files_scanned
        .checked_add(1)
        .ok_or_else(|| native_error("corrupt_repository", "analysis file count overflow"))?;
    *bytes_scanned = bytes_scanned
        .checked_add(size)
        .ok_or_else(|| native_error("corrupt_repository", "analysis byte count overflow"))?;
    if let Some(language) = content.language(path) {
        let language_bytes = languages.entry(language).or_default();
        *language_bytes = language_bytes
            .checked_add(size)
            .ok_or_else(|| native_error("corrupt_repository", "analysis language byte overflow"))?;
        *total_bytes = total_bytes
            .checked_add(size)
            .ok_or_else(|| native_error("corrupt_repository", "analysis total byte overflow"))?;
    }
    Ok(())
}

fn verified_analysis_snapshot_tree(
    repo: &gix::Repository,
    snapshot_oid: &str,
) -> Result<gix_hash::ObjectId, NativeError> {
    let commit_oid = gix_hash::ObjectId::from_hex(snapshot_oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let commit = find_graph_commit(repo, commit_oid, CommitPosition::Tip)?;
    let actual =
        gix_object::compute_hash(repo.object_hash(), gix_object::Kind::Commit, &commit.data)
            .map_err(|error| native_error("corrupt_repository", error))?;
    if actual != commit.id {
        return Err(native_error(
            "corrupt_repository",
            format_args!(
                "commit checksum mismatch: expected {}, computed {actual}",
                commit.id
            ),
        ));
    }
    commit
        .decode()
        .map(|commit| commit.tree())
        .map_err(|error| native_error("corrupt_repository", error))
}

fn analysis_file_limit(file_limit: u64) -> u64 {
    file_limit.min(ANALYSIS_FILE_LIMIT)
}

fn analysis_byte_limit(byte_limit: u64) -> u64 {
    byte_limit.min(ANALYSIS_BYTE_LIMIT)
}

fn analysis_scan_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(ANALYSIS_SCAN_DEADLINE.as_millis() as u64))
}

struct PreparedMergeCommit {
    author: gix::actor::Signature,
    committer: gix::actor::Signature,
    message: String,
}

struct MergeMetrics {
    base_oid: gix_hash::ObjectId,
    head_oid: gix_hash::ObjectId,
    ahead_by: usize,
    behind_by: usize,
}

type MergeObjectMemory = Vec<(gix_hash::ObjectId, (gix_object::Kind, Vec<u8>))>;

struct ComputedMerge {
    analysis: NativeMergeAnalysis,
    merge_oid: Option<String>,
    objects: MergeObjectMemory,
}

struct NativeMergeWorkerPool {
    capacity: usize,
    in_use: Mutex<usize>,
    available: Condvar,
}

struct NativeMergeWorkerPermit {
    pool: Arc<NativeMergeWorkerPool>,
}

struct CompletedMergeWorker<T> {
    value: T,
    _permit: Arc<NativeMergeWorkerPermit>,
}

struct MergeWorkerTicket {
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct MergeWorkerTicketResource {
    ticket: Arc<MergeWorkerTicket>,
}

enum NativeMergeWorkerResult<T> {
    Complete(Result<CompletedMergeWorker<T>, NativeError>),
    Deferred {
        error: NativeError,
        ticket: Arc<MergeWorkerTicket>,
    },
}

enum DeferredMergeResult {
    Complete(Result<(NativeMergeAnalysis, Option<String>), NativeError>),
    Deferred {
        error: NativeError,
        ticket: Arc<MergeWorkerTicket>,
    },
}

#[derive(rustler::NifTaggedEnum)]
enum NativeMergeAnalysisReply {
    Ok(NativeMergeAnalysis),
    Error(NativeError),
    Deferred(NativeError, rustler::ResourceArc<MergeWorkerTicketResource>),
}

#[derive(rustler::NifTaggedEnum)]
enum NativeMergeWriteReply {
    Ok(String),
    Error(NativeError),
    Deferred(NativeError, rustler::ResourceArc<MergeWorkerTicketResource>),
}

#[rustler::resource_impl]
impl rustler::Resource for MergeWorkerTicketResource {}

struct MergeByteBudget {
    limit: u64,
    state: Mutex<MergeByteState>,
}

struct MergeByteState {
    used: u64,
    transient_used: u64,
    objects: BTreeSet<gix_hash::ObjectId>,
}

#[derive(Debug)]
struct MergeByteLimitError {
    detail: String,
}

struct BudgetedMergeObjects<'repo> {
    repo: &'repo gix::Repository,
    budget: &'repo MergeByteBudget,
}

struct MergeByteReservation<'budget> {
    budget: &'budget MergeByteBudget,
    bytes: u64,
}

struct MergeTransientReservation<'budget> {
    budget: &'budget MergeByteBudget,
    bytes: u64,
}

struct ExactMergeObjectBuffer {
    bytes: Vec<u8>,
    expected: usize,
}

struct BudgetedMergePaths<'budget> {
    entries: BTreeMap<Vec<u8>, (u16, gix_hash::ObjectId)>,
    budget: &'budget MergeByteBudget,
    retained_bytes: u64,
}

struct PendingMergeTree<'budget> {
    oid: gix_hash::ObjectId,
    prefix: Vec<u8>,
    _reservation: Option<MergeByteReservation<'budget>>,
}

impl std::fmt::Display for MergeByteLimitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for MergeByteLimitError {}

impl MergeByteBudget {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            state: Mutex::new(MergeByteState {
                used: 0,
                transient_used: 0,
                objects: BTreeSet::new(),
            }),
        }
    }

    fn preflight_object(
        &self,
        kind: gix_object::Kind,
        size: u64,
    ) -> Result<(), MergeByteLimitError> {
        if kind == gix_object::Kind::Blob && size > MERGE_BLOB_LIMIT {
            return Err(MergeByteLimitError {
                detail: format!(
                    "merge blob size {size} exceeds the {}-byte limit",
                    MERGE_BLOB_LIMIT
                ),
            });
        }
        Ok(())
    }

    fn charge_object(
        &self,
        oid: gix_hash::ObjectId,
        kind: gix_object::Kind,
        size: u64,
    ) -> Result<(), MergeByteLimitError> {
        self.preflight_object(kind, size)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.objects.contains(&oid) {
            return Ok(());
        }
        let bytes = size
            .checked_add(MERGE_OBJECT_ENTRY_OVERHEAD)
            .ok_or_else(|| MergeByteLimitError {
                detail: "merge byte accounting overflowed".into(),
            })?;
        let used = state
            .used
            .checked_add(bytes)
            .ok_or_else(|| MergeByteLimitError {
                detail: "merge byte accounting overflowed".into(),
            })?;
        if used > self.limit {
            return Err(MergeByteLimitError {
                detail: format!(
                    "merge unique object and retained path bytes exceed the {}-byte limit",
                    self.limit
                ),
            });
        }
        state.objects.insert(oid);
        state.used = used;
        Ok(())
    }

    fn reserve(&self, bytes: u64) -> Result<MergeByteReservation<'_>, MergeByteLimitError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let used = state
            .used
            .checked_add(bytes)
            .ok_or_else(|| MergeByteLimitError {
                detail: "merge byte accounting overflowed".into(),
            })?;
        if used > self.limit {
            return Err(MergeByteLimitError {
                detail: format!(
                    "merge unique object and retained path bytes exceed the {}-byte limit",
                    self.limit
                ),
            });
        }
        state.used = used;
        Ok(MergeByteReservation {
            budget: self,
            bytes,
        })
    }

    fn reserve_transient(
        &self,
        kind: gix_object::Kind,
        size: u64,
    ) -> Result<MergeTransientReservation<'_>, MergeByteLimitError> {
        self.preflight_object(kind, size)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let transient_used =
            state
                .transient_used
                .checked_add(size)
                .ok_or_else(|| MergeByteLimitError {
                    detail: "merge transient byte accounting overflowed".into(),
                })?;
        if transient_used > self.limit {
            return Err(MergeByteLimitError {
                detail: format!(
                    "merge transient generated-object bytes exceed the {}-byte limit",
                    self.limit
                ),
            });
        }
        state.transient_used = transient_used;
        Ok(MergeTransientReservation {
            budget: self,
            bytes: size,
        })
    }

    fn release(&self, bytes: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.used = state.used.saturating_sub(bytes);
    }

    fn release_transient(&self, bytes: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.transient_used = state.transient_used.saturating_sub(bytes);
    }
}

impl MergeByteReservation<'_> {
    fn retain_in(mut self, retained_bytes: &mut u64) -> Result<(), MergeByteLimitError> {
        *retained_bytes =
            retained_bytes
                .checked_add(self.bytes)
                .ok_or_else(|| MergeByteLimitError {
                    detail: "merge retained path accounting overflowed".into(),
                })?;
        self.bytes = 0;
        Ok(())
    }
}

impl Drop for MergeByteReservation<'_> {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.budget.release(self.bytes);
        }
    }
}

impl Drop for MergeTransientReservation<'_> {
    fn drop(&mut self) {
        self.budget.release_transient(self.bytes);
    }
}

impl ExactMergeObjectBuffer {
    fn new(size: u64) -> Result<Self, gix_object::write::Error> {
        let expected = usize::try_from(size)
            .map_err(|_| "generated merge object size does not fit in memory")?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(expected)?;
        Ok(Self { bytes, expected })
    }

    fn finish(self) -> Result<Vec<u8>, gix_object::write::Error> {
        if self.bytes.len() != self.expected {
            return Err(format!(
                "generated merge object wrote {} bytes, but declared {}",
                self.bytes.len(),
                self.expected
            )
            .into());
        }
        Ok(self.bytes)
    }
}

impl std::io::Write for ExactMergeObjectBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.expected.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "generated merge object exceeded its declared size",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl std::ops::Deref for BudgetedMergePaths<'_> {
    type Target = BTreeMap<Vec<u8>, (u16, gix_hash::ObjectId)>;

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl Drop for BudgetedMergePaths<'_> {
    fn drop(&mut self) {
        self.budget.release(self.retained_bytes);
    }
}

impl gix_object::Exists for BudgetedMergeObjects<'_> {
    fn exists(&self, id: &gix_hash::oid) -> bool {
        gix_object::Exists::exists(self.repo, id)
    }
}

impl gix_object::Find for BudgetedMergeObjects<'_> {
    fn try_find<'a>(
        &self,
        id: &gix_hash::oid,
        buffer: &'a mut Vec<u8>,
    ) -> Result<Option<gix_object::Data<'a>>, gix_object::find::Error> {
        if let Some(header) = gix_object::FindHeader::try_header(self.repo, id)? {
            self.budget
                .charge_object(id.to_owned(), header.kind, header.size)
                .map_err(|error| Box::new(error) as gix_object::find::Error)?;
        }
        gix_object::Find::try_find(self.repo, id, buffer)
    }
}

impl gix_object::FindHeader for BudgetedMergeObjects<'_> {
    fn try_header(
        &self,
        id: &gix_hash::oid,
    ) -> Result<Option<gix_object::Header>, gix_object::find::Error> {
        gix_object::FindHeader::try_header(self.repo, id)
    }
}

impl gix_object::Write for BudgetedMergeObjects<'_> {
    fn write(
        &self,
        object: &dyn gix_object::WriteTo,
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        let _transient = self.reserve_transient_write(object.kind(), object.size())?;
        let mut buffer = ExactMergeObjectBuffer::new(object.size())?;
        object.write_to(&mut buffer)?;
        let bytes = buffer.finish()?;
        self.write_computed(object.kind(), &bytes)
    }

    fn write_buf(
        &self,
        kind: gix_object::Kind,
        from: &[u8],
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        let _transient = self.reserve_transient_write(kind, from.len() as u64)?;
        self.write_computed(kind, from)
    }

    fn write_buf_with_known_id(
        &self,
        kind: gix_object::Kind,
        from: &[u8],
        id: gix_hash::ObjectId,
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        let _transient = self.reserve_transient_write(kind, from.len() as u64)?;
        self.write_known(kind, from, id)
    }

    fn write_stream(
        &self,
        kind: gix_object::Kind,
        size: u64,
        from: &mut dyn std::io::Read,
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        let _transient = self.reserve_transient_write(kind, size)?;
        let bytes = Self::read_exact_stream(size, from)?;
        self.write_computed(kind, &bytes)
    }

    fn write_stream_with_known_id(
        &self,
        kind: gix_object::Kind,
        size: u64,
        from: &mut dyn std::io::Read,
        id: gix_hash::ObjectId,
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        let _transient = self.reserve_transient_write(kind, size)?;
        let bytes = Self::read_exact_stream(size, from)?;
        self.write_known(kind, &bytes, id)
    }
}

impl BudgetedMergeObjects<'_> {
    fn reserve_transient_write(
        &self,
        kind: gix_object::Kind,
        size: u64,
    ) -> Result<MergeTransientReservation<'_>, gix_object::write::Error> {
        self.budget
            .reserve_transient(kind, size)
            .map_err(|error| Box::new(error) as gix_object::write::Error)
    }

    fn write_computed(
        &self,
        kind: gix_object::Kind,
        from: &[u8],
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        let oid = gix_object::compute_hash(self.repo.object_hash(), kind, from)?;
        self.write_known(kind, from, oid)
    }

    fn write_known(
        &self,
        kind: gix_object::Kind,
        from: &[u8],
        oid: gix_hash::ObjectId,
    ) -> Result<gix_hash::ObjectId, gix_object::write::Error> {
        self.budget
            .charge_object(oid, kind, from.len() as u64)
            .map_err(|error| Box::new(error) as gix_object::write::Error)?;
        gix_object::Write::write_buf_with_known_id(self.repo, kind, from, oid)
    }

    fn read_exact_stream(
        size: u64,
        mut from: &mut dyn std::io::Read,
    ) -> Result<Vec<u8>, gix_object::write::Error> {
        let mut buffer = ExactMergeObjectBuffer::new(size)?;
        {
            let mut declared = std::io::Read::take(&mut from, size);
            std::io::copy(&mut declared, &mut buffer)?;
        }
        let bytes = buffer.finish()?;
        let mut extra = [0_u8; 1];
        if from.read(&mut extra)? != 0 {
            return Err(
                format!("generated merge object exceeded its declared {size} bytes").into(),
            );
        }
        Ok(bytes)
    }
}

impl NativeMergeWorkerPool {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            in_use: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    fn acquire(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<NativeMergeWorkerPermit, NativeError> {
        let mut in_use = self
            .in_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(native_error(
                    "scan_timeout",
                    "merge worker admission exceeded the 30-second deadline",
                ));
            }
            if *in_use < self.capacity {
                *in_use += 1;
                return Ok(NativeMergeWorkerPermit {
                    pool: Arc::clone(self),
                });
            }

            let (guard, wait) = self
                .available
                .wait_timeout(in_use, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            in_use = guard;
            if wait.timed_out() && *in_use >= self.capacity {
                return Err(native_error(
                    "scan_timeout",
                    "merge worker admission exceeded the 30-second deadline",
                ));
            }
        }
    }

    #[cfg(test)]
    fn in_use(&self) -> usize {
        *self
            .in_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for NativeMergeWorkerPermit {
    fn drop(&mut self) {
        let mut in_use = self
            .pool
            .in_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *in_use = in_use.saturating_sub(1);
        self.pool.available.notify_one();
    }
}

fn native_merge_worker_pool(write: bool) -> Arc<NativeMergeWorkerPool> {
    static ANALYSIS_POOL: OnceLock<Arc<NativeMergeWorkerPool>> = OnceLock::new();
    static WRITE_POOL: OnceLock<Arc<NativeMergeWorkerPool>> = OnceLock::new();

    if write {
        Arc::clone(
            WRITE_POOL.get_or_init(|| Arc::new(NativeMergeWorkerPool::new(MERGE_WRITE_WORKERS))),
        )
    } else {
        Arc::clone(
            ANALYSIS_POOL
                .get_or_init(|| Arc::new(NativeMergeWorkerPool::new(MERGE_ANALYSIS_WORKERS))),
        )
    }
}

#[rustler::nif(schedule = "DirtyIo")]
#[allow(clippy::too_many_arguments)]
fn merge_analysis(
    path: String,
    base_oid: String,
    head_oid: String,
    commit_limit: usize,
    tree_entry_limit: usize,
    changed_path_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> NativeMergeAnalysisReply {
    match bounded_merge_deferred(
        &path,
        &base_oid,
        &head_oid,
        commit_limit,
        tree_entry_limit,
        changed_path_limit,
        byte_limit,
        deadline_ms,
        None,
        false,
    ) {
        DeferredMergeResult::Complete(Ok((analysis, _))) => NativeMergeAnalysisReply::Ok(analysis),
        DeferredMergeResult::Complete(Err(error)) => NativeMergeAnalysisReply::Error(error),
        DeferredMergeResult::Deferred { error, ticket } => NativeMergeAnalysisReply::Deferred(
            error,
            rustler::ResourceArc::new(MergeWorkerTicketResource { ticket }),
        ),
    }
}

#[rustler::nif(schedule = "DirtyIo")]
#[allow(clippy::too_many_arguments)]
fn write_merge_commit(
    path: String,
    base_oid: String,
    head_oid: String,
    author: NativeSignature,
    committer: NativeSignature,
    message: Vec<u8>,
    commit_limit: usize,
    tree_entry_limit: usize,
    changed_path_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> NativeMergeWriteReply {
    // All caller-controlled commit bytes are validated before the repository is opened or a merge
    // result is computed, and therefore before any object can be inserted.
    let commit = match (
        validated_merge_signature(author),
        validated_merge_signature(committer),
        validated_merge_message(message),
    ) {
        (Ok(author), Ok(committer), Ok(message)) => PreparedMergeCommit {
            author,
            committer,
            message,
        },
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return NativeMergeWriteReply::Error(error);
        }
    };
    match bounded_merge_deferred(
        &path,
        &base_oid,
        &head_oid,
        commit_limit,
        tree_entry_limit,
        changed_path_limit,
        byte_limit,
        deadline_ms,
        Some(commit),
        false,
    ) {
        DeferredMergeResult::Complete(Ok((_, Some(merge_oid)))) => {
            NativeMergeWriteReply::Ok(merge_oid)
        }
        DeferredMergeResult::Complete(Ok((_, None))) => NativeMergeWriteReply::Error(native_error(
            "corrupt_repository",
            "merge commit was not produced",
        )),
        DeferredMergeResult::Complete(Err(error)) => NativeMergeWriteReply::Error(error),
        DeferredMergeResult::Deferred { error, ticket } => NativeMergeWriteReply::Deferred(
            error,
            rustler::ResourceArc::new(MergeWorkerTicketResource { ticket }),
        ),
    }
}

#[rustler::nif(schedule = "DirtyIo")]
#[allow(clippy::too_many_arguments)]
fn write_merge_tree(
    path: String,
    base_oid: String,
    head_oid: String,
    commit_limit: usize,
    tree_entry_limit: usize,
    changed_path_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> NativeMergeWriteReply {
    match bounded_merge_deferred(
        &path,
        &base_oid,
        &head_oid,
        commit_limit,
        tree_entry_limit,
        changed_path_limit,
        byte_limit,
        deadline_ms,
        None,
        true,
    ) {
        DeferredMergeResult::Complete(Ok((_, Some(tree)))) => NativeMergeWriteReply::Ok(tree),
        DeferredMergeResult::Complete(Ok((_, None))) => NativeMergeWriteReply::Error(native_error(
            "corrupt_repository",
            "merge tree was not produced",
        )),
        DeferredMergeResult::Complete(Err(error)) => NativeMergeWriteReply::Error(error),
        DeferredMergeResult::Deferred { error, ticket } => NativeMergeWriteReply::Deferred(
            error,
            rustler::ResourceArc::new(MergeWorkerTicketResource { ticket }),
        ),
    }
}

#[rustler::nif(schedule = "DirtyIo")]
#[allow(clippy::too_many_arguments)]
fn write_commit_from_tree(
    path: String,
    tree_oid: String,
    base_oid: String,
    head_oid: String,
    author: NativeSignature,
    committer: NativeSignature,
    message: Vec<u8>,
    byte_limit: u64,
    deadline_ms: u64,
) -> NativeMergeWriteReply {
    let commit = match (
        validated_merge_signature(author),
        validated_merge_signature(committer),
        validated_merge_message(message),
    ) {
        (Ok(author), Ok(committer), Ok(message)) => PreparedMergeCommit {
            author,
            committer,
            message,
        },
        (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
            return NativeMergeWriteReply::Error(error);
        }
    };
    let deadline = Instant::now() + merge_scan_duration(deadline_ms);
    let worker_path = path.clone();
    let completed = match run_merge_worker(deadline, true, move |cancelled| {
        check_merge_worker(&cancelled, deadline)?;
        let mut repo = open_physical_bare_repository(&worker_path)?.with_object_memory();
        let budget = MergeByteBudget::new(merge_byte_limit(byte_limit));
        let base = parse_merge_commit_oid(&repo, &base_oid, &budget, deadline)?;
        let head = parse_merge_commit_oid(&repo, &head_oid, &budget, deadline)?;
        let tree = gix_hash::ObjectId::from_hex(tree_oid.as_bytes())
            .map_err(|error| native_error("object_not_found", error))?;
        charge_merge_object(&repo, tree, &budget)?;
        if repo.find_header(tree).map_err(diff_read_error)?.kind() != gix_object::Kind::Tree {
            return Err(native_error(
                "invalid_input",
                "expected an existing tree object",
            ));
        }
        // No merge/filter configuration participates: every commit byte comes
        // from this durable tree, the two explicit parents and fixed metadata.
        let object = gix_object::Commit {
            tree,
            parents: vec![base, head].into(),
            author: commit.author,
            committer: commit.committer,
            encoding: None,
            message: commit.message.into(),
            extra_headers: Vec::new(),
        };
        check_merge_worker(&cancelled, deadline)?;
        let oid = gix_object::Write::write(&repo, &object).map_err(merge_boxed_operation_error)?;
        charge_merge_object(&repo, oid, &budget)?;
        check_merge_worker(&cancelled, deadline)?;
        Ok((oid.to_string(), take_merge_object_memory(&mut repo)?))
    }) {
        NativeMergeWorkerResult::Complete(Ok(completed)) => completed,
        NativeMergeWorkerResult::Complete(Err(error)) => {
            return NativeMergeWriteReply::Error(error);
        }
        NativeMergeWorkerResult::Deferred { error, ticket } => {
            return NativeMergeWriteReply::Deferred(
                error,
                rustler::ResourceArc::new(MergeWorkerTicketResource { ticket }),
            );
        }
    };
    let CompletedMergeWorker {
        value: (oid, objects),
        _permit: permit,
    } = completed;
    if let Err(error) =
        check_merge_deadline(deadline).and_then(|()| publish_merge_objects(path, objects))
    {
        return NativeMergeWriteReply::Error(error);
    }
    drop(permit);
    NativeMergeWriteReply::Ok(oid)
}

#[allow(clippy::too_many_arguments)]
fn bounded_merge_deferred(
    path: &str,
    base_oid: &str,
    head_oid: &str,
    commit_limit: usize,
    tree_entry_limit: usize,
    changed_path_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
    commit: Option<PreparedMergeCommit>,
    tree_only: bool,
) -> DeferredMergeResult {
    let deadline = Instant::now() + merge_scan_duration(deadline_ms);
    if let Err(error) = check_merge_deadline(deadline) {
        return DeferredMergeResult::Complete(Err(error));
    }

    let publish = commit.is_some() || tree_only;
    let worker_path = path.to_owned();
    let publish_path = worker_path.clone();
    let base_oid = base_oid.to_owned();
    let head_oid = head_oid.to_owned();
    let completed = match run_merge_worker(deadline, publish, move |cancelled| {
        compute_bounded_merge(
            worker_path,
            base_oid,
            head_oid,
            commit_limit,
            tree_entry_limit,
            changed_path_limit,
            byte_limit,
            deadline,
            commit,
            tree_only,
            cancelled,
        )
    }) {
        NativeMergeWorkerResult::Complete(result) => match result {
            Ok(completed) => completed,
            Err(error) => return DeferredMergeResult::Complete(Err(error)),
        },
        NativeMergeWorkerResult::Deferred { error, ticket } => {
            return DeferredMergeResult::Deferred { error, ticket };
        }
    };
    let CompletedMergeWorker {
        value: computed,
        _permit: permit,
    } = completed;

    if publish {
        // This is the final cancellation/deadline boundary. Once publication starts, storage
        // errors may leave unreachable content-addressed objects, but this primitive never moves
        // a ref and never returns a deadline error after the first object write begins.
        if let Err(error) = check_merge_deadline(deadline) {
            return DeferredMergeResult::Complete(Err(error));
        }
        if let Err(error) = publish_merge_objects(publish_path, computed.objects) {
            return DeferredMergeResult::Complete(Err(error));
        }
    }

    let result = (computed.analysis, computed.merge_oid);
    drop(permit);
    DeferredMergeResult::Complete(Ok(result))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn bounded_merge(
    path: &str,
    base_oid: &str,
    head_oid: &str,
    commit_limit: usize,
    tree_entry_limit: usize,
    changed_path_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
    commit: Option<PreparedMergeCommit>,
) -> Result<(NativeMergeAnalysis, Option<String>), NativeError> {
    match bounded_merge_deferred(
        path,
        base_oid,
        head_oid,
        commit_limit,
        tree_entry_limit,
        changed_path_limit,
        byte_limit,
        deadline_ms,
        commit,
        false,
    ) {
        DeferredMergeResult::Complete(result) => result,
        DeferredMergeResult::Deferred { error, ticket } => {
            await_merge_worker_impl(ticket)?;
            Err(error)
        }
    }
}

fn run_merge_worker<T, F>(deadline: Instant, write: bool, task: F) -> NativeMergeWorkerResult<T>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> Result<T, NativeError> + Send + 'static,
{
    run_merge_worker_in_pool(deadline, native_merge_worker_pool(write), task)
}

fn run_merge_worker_in_pool<T, F>(
    deadline: Instant,
    pool: Arc<NativeMergeWorkerPool>,
    task: F,
) -> NativeMergeWorkerResult<T>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> Result<T, NativeError> + Send + 'static,
{
    if let Err(error) = check_merge_deadline(deadline) {
        return NativeMergeWorkerResult::Complete(Err(error));
    }
    let permit = match pool.acquire(deadline) {
        Ok(permit) => Arc::new(permit),
        Err(error) => return NativeMergeWorkerResult::Complete(Err(error)),
    };
    if let Err(error) = check_merge_deadline(deadline) {
        return NativeMergeWorkerResult::Complete(Err(error));
    }
    let worker_permit = Arc::clone(&permit);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let (sender, receiver) = mpsc::sync_channel(1);
    let handle = match std::thread::Builder::new()
        .name("fornacast-merge-compute".into())
        .stack_size(MERGE_WORKER_STACK_SIZE)
        .spawn(move || {
            let _permit = worker_permit;
            let result = task(Arc::clone(&worker_cancelled));
            if !worker_cancelled.load(Ordering::Acquire) {
                let _ = sender.send(result);
            }
        }) {
        Ok(handle) => handle,
        Err(error) => {
            return NativeMergeWorkerResult::Complete(Err(native_error(
                "storage_unavailable",
                error,
            )));
        }
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    let result = if remaining.is_zero() {
        Err(mpsc::RecvTimeoutError::Timeout)
    } else {
        receiver.recv_timeout(remaining)
    };

    match result {
        Ok(result) if Instant::now() < deadline => {
            let joined = handle
                .join()
                .map_err(|_| native_error("corrupt_repository", "merge worker panicked"));
            NativeMergeWorkerResult::Complete(joined.and_then(|()| {
                result.map(|value| CompletedMergeWorker {
                    value,
                    _permit: permit,
                })
            }))
        }
        Ok(_) => {
            cancelled.store(true, Ordering::Release);
            let result = handle
                .join()
                .map_err(|_| native_error("corrupt_repository", "merge worker panicked"))
                .and(Err(native_error(
                    "scan_timeout",
                    "merge analysis exceeded the 30-second deadline",
                )));
            NativeMergeWorkerResult::Complete(result)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            cancelled.store(true, Ordering::Release);
            NativeMergeWorkerResult::Deferred {
                error: native_error(
                    "scan_timeout",
                    "merge analysis exceeded the 30-second deadline",
                ),
                ticket: Arc::new(MergeWorkerTicket {
                    handle: Mutex::new(Some(handle)),
                }),
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            cancelled.store(true, Ordering::Release);
            let result = handle
                .join()
                .map_err(|_| native_error("corrupt_repository", "merge worker panicked"))
                .and(Err(native_error(
                    "corrupt_repository",
                    "merge worker exited without a result",
                )));
            NativeMergeWorkerResult::Complete(result)
        }
    }
}

#[rustler::nif(schedule = "DirtyIo")]
fn await_merge_worker(
    ticket: rustler::ResourceArc<MergeWorkerTicketResource>,
) -> Result<(), NativeError> {
    await_merge_worker_impl(Arc::clone(&ticket.ticket))
}

fn await_merge_worker_impl(ticket: Arc<MergeWorkerTicket>) -> Result<(), NativeError> {
    let handle = ticket
        .handle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    match handle {
        Some(handle) => handle.join().map_err(|_| {
            native_error(
                "corrupt_repository",
                "timed-out merge worker panicked before exit",
            )
        }),
        None => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_bounded_merge(
    path: String,
    base_oid: String,
    head_oid: String,
    commit_limit: usize,
    tree_entry_limit: usize,
    changed_path_limit: usize,
    byte_limit: u64,
    deadline: Instant,
    commit: Option<PreparedMergeCommit>,
    tree_only: bool,
    cancelled: Arc<AtomicBool>,
) -> Result<ComputedMerge, NativeError> {
    check_merge_worker(&cancelled, deadline)?;
    #[cfg(test)]
    MERGE_WORKERS_STARTED.fetch_add(1, Ordering::Relaxed);

    let commit_limit = merge_commit_limit(commit_limit);
    let tree_entry_limit = merge_tree_entry_limit(tree_entry_limit);
    let changed_path_limit = merge_changed_path_limit(changed_path_limit);
    let byte_budget = MergeByteBudget::new(merge_byte_limit(byte_limit));
    let mut repo = open_physical_bare_repository(&path)?.with_object_memory();
    let base_oid = parse_merge_commit_oid(&repo, &base_oid, &byte_budget, deadline)?;
    let head_oid = parse_merge_commit_oid(&repo, &head_oid, &byte_budget, deadline)?;
    let metrics = merge_metrics(
        &repo,
        base_oid,
        head_oid,
        commit_limit,
        &byte_budget,
        deadline,
    )?;

    let merge_base_oid = repo
        .merge_base(base_oid, head_oid)
        .map_err(|error| native_error("merge_conflict", error))?
        .detach();
    check_merge_deadline(deadline)?;

    let base_tree = merge_commit_tree(&repo, base_oid, &byte_budget, deadline)?;
    let head_tree = merge_commit_tree(&repo, head_oid, &byte_budget, deadline)?;
    let merge_base_tree = merge_commit_tree(&repo, merge_base_oid, &byte_budget, deadline)?;
    let mut tree_entries_scanned = 0_usize;
    let ancestor_paths = flatten_merge_tree(
        &repo,
        merge_base_tree,
        &mut tree_entries_scanned,
        tree_entry_limit,
        &byte_budget,
        deadline,
    )?;
    let head_paths = flatten_merge_tree(
        &repo,
        head_tree,
        &mut tree_entries_scanned,
        tree_entry_limit,
        &byte_budget,
        deadline,
    )?;
    // Scan our side independently as part of the hard total work budget before invoking gix's
    // in-memory three-way merge.
    flatten_merge_tree(
        &repo,
        base_tree,
        &mut tree_entries_scanned,
        tree_entry_limit,
        &byte_budget,
        deadline,
    )?;
    let changed_paths =
        count_changed_merge_paths(&ancestor_paths, &head_paths, changed_path_limit, deadline)?;
    drop(ancestor_paths);
    drop(head_paths);

    check_merge_deadline(deadline)?;
    let options = repo
        .tree_merge_options()
        .map_err(|error| native_error("corrupt_repository", error))?
        .with_rewrites(None)
        .with_fail_on_conflict(Some(gix::merge::tree::TreatAsUnresolved::git()));
    let commit_options: gix::merge::commit::Options = options.into();
    let labels = gix::merge::blob::builtin_driver::text::Labels::default();

    // Build both gix resource caches from the supplied base tree instead of HEAD. Empty driver
    // lists keep all merging inside gix's built-in implementation and prevent configured external
    // diff or merge programs from being executed.
    let (diff_filter, _) = repo
        .filter_pipeline(Some(base_tree))
        .map_err(|error| native_error("corrupt_repository", error))?;
    let (diff_filter, diff_attributes) = diff_filter.into_parts();
    let diff_pipeline = gix::diff::blob::Pipeline::new(
        Default::default(),
        diff_filter,
        Vec::new(),
        Default::default(),
    );
    let mut diff_cache = gix::diff::blob::Platform::new(
        Default::default(),
        diff_pipeline,
        gix::diff::blob::pipeline::Mode::ToGit,
        diff_attributes,
    );
    let (merge_filter, _) = repo
        .filter_pipeline(Some(base_tree))
        .map_err(|error| native_error("corrupt_repository", error))?;
    let (merge_filter, merge_attributes) = merge_filter.into_parts();
    let merge_pipeline = gix::merge::plumbing::blob::Pipeline::new(
        Default::default(),
        merge_filter,
        gix::merge::plumbing::blob::pipeline::Options {
            large_file_threshold_bytes: MERGE_BLOB_LIMIT,
        },
    );
    let mut blob_merge = gix::merge::plumbing::blob::Platform::new(
        merge_pipeline,
        gix::merge::plumbing::blob::pipeline::Mode::ToGit,
        merge_attributes,
        Vec::new(),
        gix::merge::plumbing::blob::platform::Options {
            default_driver: None,
        },
    );
    let commit_graph = repo
        .commit_graph_if_enabled()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let mut graph = repo.revision_graph(commit_graph.as_ref());
    let budgeted_objects = BudgetedMergeObjects {
        repo: &repo,
        budget: &byte_budget,
    };
    let outcome = gix::merge::plumbing::commit(
        base_oid,
        head_oid,
        labels,
        &mut graph,
        &mut diff_cache,
        &mut blob_merge,
        &budgeted_objects,
        &mut |oid| oid.to_string(),
        commit_options.into(),
    )
    .map_err(merge_operation_error)?;
    drop(graph);
    drop(commit_graph);
    drop(blob_merge);
    drop(diff_cache);
    check_merge_worker(&cancelled, deadline)?;
    let mergeable = !outcome
        .tree_merge
        .has_unresolved_conflicts(gix::merge::tree::TreatAsUnresolved::git());

    let native_analysis = (
        (metrics.base_oid.to_string(), merge_base_oid.to_string()),
        metrics.head_oid.to_string(),
        mergeable,
        usize_to_u64(metrics.ahead_by, "ahead count")?,
        usize_to_u64(metrics.behind_by, "behind count")?,
        usize_to_u64(metrics.ahead_by, "commit count")?,
        usize_to_u64(changed_paths, "changed path count")?,
    );

    if !mergeable {
        return if commit.is_some() || tree_only {
            Err(native_error(
                "merge_conflict",
                "base and head have unresolved merge conflicts",
            ))
        } else {
            Ok(ComputedMerge {
                analysis: native_analysis,
                merge_oid: None,
                objects: Vec::new(),
            })
        };
    }

    let mut tree_merge = outcome.tree_merge;
    let merged_tree = tree_merge
        .tree
        .write(|tree| gix_object::Write::write(&budgeted_objects, tree))
        .map_err(merge_boxed_operation_error)?;
    drop(tree_merge);
    check_merge_deadline(deadline)?;
    flatten_merge_tree(
        &repo,
        merged_tree,
        &mut tree_entries_scanned,
        tree_entry_limit,
        &byte_budget,
        deadline,
    )?;

    if tree_only {
        check_merge_worker(&cancelled, deadline)?;
        // Recursive/crisscross merge-base computation may create virtual
        // commits in object memory. A tree checkpoint must publish no commit.
        let mut objects = take_merge_object_memory(&mut repo)?;
        objects.retain(|(_, (kind, _))| {
            matches!(kind, gix_object::Kind::Tree | gix_object::Kind::Blob)
        });
        return Ok(ComputedMerge {
            analysis: native_analysis,
            merge_oid: Some(merged_tree.to_string()),
            objects,
        });
    }

    let Some(commit) = commit else {
        return Ok(ComputedMerge {
            analysis: native_analysis,
            merge_oid: None,
            objects: Vec::new(),
        });
    };

    check_merge_deadline(deadline)?;
    let commit_object = gix_object::Commit {
        tree: merged_tree,
        parents: vec![base_oid, head_oid].into(),
        author: commit.author,
        committer: commit.committer,
        encoding: None,
        message: commit.message.into(),
        extra_headers: Vec::new(),
    };
    let merge_oid = gix_object::Write::write(&budgeted_objects, &commit_object)
        .map_err(merge_boxed_operation_error)?;
    check_merge_worker(&cancelled, deadline)?;
    let objects = take_merge_object_memory(&mut repo)?;
    Ok(ComputedMerge {
        analysis: native_analysis,
        merge_oid: Some(merge_oid.to_string()),
        objects,
    })
}

fn merge_metrics(
    repo: &gix::Repository,
    base_oid: gix_hash::ObjectId,
    head_oid: gix_hash::ObjectId,
    commit_limit: usize,
    byte_budget: &MergeByteBudget,
    deadline: Instant,
) -> Result<MergeMetrics, NativeError> {
    let mut globally_visited = BTreeSet::new();
    let base_reachable = collect_merge_reachable(
        repo,
        base_oid,
        &mut globally_visited,
        commit_limit,
        byte_budget,
        deadline,
    )?;
    let head_reachable = collect_merge_reachable(
        repo,
        head_oid,
        &mut globally_visited,
        commit_limit,
        byte_budget,
        deadline,
    )?;
    let ahead_by = head_reachable.difference(&base_reachable).count();
    let behind_by = base_reachable.difference(&head_reachable).count();
    check_merge_deadline(deadline)?;
    Ok(MergeMetrics {
        base_oid,
        head_oid,
        ahead_by,
        behind_by,
    })
}

fn collect_merge_reachable(
    repo: &gix::Repository,
    tip: gix_hash::ObjectId,
    globally_visited: &mut BTreeSet<gix_hash::ObjectId>,
    commit_limit: usize,
    byte_budget: &MergeByteBudget,
    deadline: Instant,
) -> Result<BTreeSet<gix_hash::ObjectId>, NativeError> {
    let mut pending = vec![tip];
    let mut reachable = BTreeSet::new();

    while let Some(oid) = pending.pop() {
        check_merge_deadline(deadline)?;
        if !reachable.insert(oid) {
            continue;
        }
        if !globally_visited.contains(&oid) {
            if globally_visited.len() >= commit_limit {
                return Err(native_error(
                    "commit_limit",
                    "merge analysis exceeded the 50,000-commit limit",
                ));
            }
            globally_visited.insert(oid);
        }
        let position = if oid == tip {
            CommitPosition::Tip
        } else {
            CommitPosition::Ancestor
        };
        charge_merge_object(repo, oid, byte_budget)?;
        let node = load_commit_node(repo, oid, position, deadline)?;
        for parent in node.parents {
            check_merge_deadline(deadline)?;
            pending.push(parent);
        }
    }
    Ok(reachable)
}

fn flatten_merge_tree<'budget>(
    repo: &gix::Repository,
    root: gix_hash::ObjectId,
    entries_scanned: &mut usize,
    tree_entry_limit: usize,
    byte_budget: &'budget MergeByteBudget,
    deadline: Instant,
) -> Result<BudgetedMergePaths<'budget>, NativeError> {
    let mut pending = vec![PendingMergeTree {
        oid: root,
        prefix: Vec::new(),
        _reservation: None,
    }];
    let mut paths = BudgetedMergePaths {
        entries: BTreeMap::new(),
        budget: byte_budget,
        retained_bytes: 0,
    };

    while let Some(PendingMergeTree {
        oid: tree_oid,
        prefix,
        _reservation,
    }) = pending.pop()
    {
        check_merge_deadline(deadline)?;
        charge_merge_object(repo, tree_oid, byte_budget)?;
        let tree = load_merge_tree(repo, tree_oid, deadline)?;
        let mut previous = None;
        for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
            check_merge_deadline(deadline)?;
            if *entries_scanned >= tree_entry_limit {
                return Err(native_error(
                    "tree_entry_limit",
                    "merge analysis exceeded the 100,000-tree-entry limit",
                ));
            }
            *entries_scanned = entries_scanned.checked_add(1).ok_or_else(|| {
                native_error("corrupt_repository", "merge tree entry count overflow")
            })?;
            let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
            let name: &[u8] = entry.filename.as_ref();
            validate_tree_entry(&mut previous, name, entry.mode.value())?;
            let path_len = prefix
                .len()
                .checked_add(usize::from(!prefix.is_empty()))
                .and_then(|length| length.checked_add(name.len()))
                .ok_or_else(|| native_error("corrupt_repository", "merge path length overflow"))?;
            if path_len > 4096 {
                return Err(native_error(
                    "corrupt_repository",
                    "merge tree path exceeds 4096 bytes",
                ));
            }
            let retained_bytes = u64::try_from(path_len)
                .ok()
                .and_then(|length| length.checked_add(MERGE_PATH_ENTRY_OVERHEAD))
                .ok_or_else(|| {
                    native_error("corrupt_repository", "merge retained path size overflow")
                })?;
            let reservation = byte_budget
                .reserve(retained_bytes)
                .map_err(|error| native_error("merge_byte_limit", error))?;
            let mut path = Vec::with_capacity(path_len);
            path.extend_from_slice(&prefix);
            if !prefix.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            let oid = entry.oid.to_owned();
            if entry.mode.is_tree() {
                pending.push(PendingMergeTree {
                    oid,
                    prefix: path,
                    _reservation: Some(reservation),
                });
            } else {
                charge_merge_object(repo, oid, byte_budget)?;
                if paths
                    .entries
                    .insert(path, (entry.mode.value(), oid))
                    .is_some()
                {
                    return Err(native_error(
                        "corrupt_repository",
                        "merge tree contains a duplicate path",
                    ));
                }
                reservation
                    .retain_in(&mut paths.retained_bytes)
                    .map_err(|error| native_error("merge_byte_limit", error))?;
            }
        }
    }
    check_merge_deadline(deadline)?;
    Ok(paths)
}

fn count_changed_merge_paths(
    ancestor: &BTreeMap<Vec<u8>, (u16, gix_hash::ObjectId)>,
    head: &BTreeMap<Vec<u8>, (u16, gix_hash::ObjectId)>,
    changed_path_limit: usize,
    deadline: Instant,
) -> Result<usize, NativeError> {
    let mut changed = 0_usize;
    for (path, state) in ancestor {
        check_merge_deadline(deadline)?;
        if head.get(path) != Some(state) {
            record_changed_merge_path(&mut changed, changed_path_limit)?;
        }
    }
    for path in head.keys() {
        check_merge_deadline(deadline)?;
        if !ancestor.contains_key(path) {
            record_changed_merge_path(&mut changed, changed_path_limit)?;
        }
    }
    Ok(changed)
}

fn record_changed_merge_path(
    changed: &mut usize,
    changed_path_limit: usize,
) -> Result<(), NativeError> {
    if *changed >= changed_path_limit {
        return Err(native_error(
            "changed_path_limit",
            "merge analysis exceeded the 10,000-changed-path limit",
        ));
    }
    *changed = changed
        .checked_add(1)
        .ok_or_else(|| native_error("corrupt_repository", "changed path count overflow"))?;
    Ok(())
}

fn charge_merge_object(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    byte_budget: &MergeByteBudget,
) -> Result<(), NativeError> {
    let header = repo.find_header(oid).map_err(diff_read_error)?;
    byte_budget
        .charge_object(oid, header.kind(), header.size())
        .map_err(|error| native_error("merge_byte_limit", error))
}

fn take_merge_object_memory(repo: &mut gix::Repository) -> Result<MergeObjectMemory, NativeError> {
    let mut storage = repo
        .objects
        .take_object_memory()
        .ok_or_else(|| native_error("corrupt_repository", "merge object memory was not enabled"))?;
    Ok(storage.drain().collect())
}

fn publish_merge_objects(path: String, mut objects: MergeObjectMemory) -> Result<(), NativeError> {
    objects.sort_by_key(|(_, (kind, _))| match kind {
        gix_object::Kind::Blob => 0,
        gix_object::Kind::Tree => 1,
        gix_object::Kind::Commit => 2,
        gix_object::Kind::Tag => 3,
    });

    // gix's loose-object encoder keeps a 32 KiB compression buffer on the stack. The BEAM dirty
    // I/O scheduler stack can be smaller than that buffer, so publish on a joined worker with an
    // explicit stack. Publication is deliberately outside the merge deadline: a storage failure
    // can leave unreachable content-addressed objects, but this primitive never updates a ref.
    std::thread::Builder::new()
        .name("fornacast-merge-publish".into())
        .stack_size(MERGE_WORKER_STACK_SIZE)
        .spawn(move || publish_merge_objects_on_worker(&path, objects))
        .map_err(|error| native_error("storage_unavailable", error))?
        .join()
        .map_err(|_| native_error("corrupt_repository", "merge object publication panicked"))?
}

fn publish_merge_objects_on_worker(
    path: &str,
    objects: MergeObjectMemory,
) -> Result<(), NativeError> {
    use gix_object::Write as ObjectWrite;

    let repo = open_physical_bare_repository(path)?;
    for (oid, (kind, data)) in objects {
        ObjectWrite::write_buf_with_known_id(&repo, kind, &data, oid)
            .map_err(|error| native_error("storage_unavailable", error))?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MaterializeObjectKind {
    Commit,
    Tree,
    Blob,
}

enum MaterializeFrame {
    Visit {
        oid: gix_hash::ObjectId,
        expected: MaterializeObjectKind,
        head: bool,
    },
    Finish {
        oid: gix_hash::ObjectId,
        kind: gix_object::Kind,
        data: Option<Vec<u8>>,
    },
}

#[rustler::nif(schedule = "DirtyIo")]
fn materialize_merge_head(
    source_path: String,
    destination_path: String,
    head_oid: String,
    commit_limit: usize,
    tree_entry_limit: usize,
    byte_limit: u64,
    deadline_ms: u64,
) -> NativeMergeWriteReply {
    let deadline = Instant::now() + merge_scan_duration(deadline_ms);
    let publish_path = destination_path.clone();
    let completed = match run_merge_worker(deadline, true, move |cancelled| {
        compute_materialize_merge_head(
            source_path,
            destination_path,
            head_oid,
            commit_limit,
            tree_entry_limit,
            byte_limit,
            deadline,
            cancelled,
        )
    }) {
        NativeMergeWorkerResult::Complete(Ok(completed)) => completed,
        NativeMergeWorkerResult::Complete(Err(error)) => {
            return NativeMergeWriteReply::Error(error);
        }
        NativeMergeWorkerResult::Deferred { error, ticket } => {
            // The caller owns repository read/write leases. Keep this NIF invocation inside those
            // leases until the cancelled bounded worker has actually stopped touching either ODB.
            return match await_merge_worker_impl(ticket) {
                Ok(()) => NativeMergeWriteReply::Error(error),
                Err(join_error) => NativeMergeWriteReply::Error(join_error),
            };
        }
    };
    let CompletedMergeWorker {
        value: (head, objects),
        _permit: permit,
    } = completed;

    // This is the last deadline boundary. Publication may leave unreachable objects on a storage
    // failure, but all source and destination validation completes before the first write. The
    // native write-pool permit remains held through publication, bounding publisher concurrency.
    if let Err(error) =
        check_merge_deadline(deadline).and_then(|()| publish_merge_objects(publish_path, objects))
    {
        return NativeMergeWriteReply::Error(error);
    }
    drop(permit);
    NativeMergeWriteReply::Ok(head)
}

#[allow(clippy::too_many_arguments)]
fn compute_materialize_merge_head(
    source_path: String,
    destination_path: String,
    head_oid: String,
    commit_limit: usize,
    tree_entry_limit: usize,
    byte_limit: u64,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
) -> Result<(String, MergeObjectMemory), NativeError> {
    check_merge_worker(&cancelled, deadline)?;
    let byte_limit = merge_byte_limit(byte_limit);
    let source = open_bounded_physical_bare_repository(&source_path, MERGE_BYTE_LIMIT)?;
    let destination = open_bounded_physical_bare_repository(&destination_path, MERGE_BYTE_LIMIT)?;
    if source.object_hash() != destination.object_hash() {
        return Err(native_error(
            "invalid_input",
            "source and destination repository object formats differ",
        ));
    }

    let head = gix_hash::ObjectId::from_hex(head_oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    if head.kind() != source.object_hash() {
        return Err(native_error(
            "invalid_input",
            "head object ID format does not match the repositories",
        ));
    }

    let commit_limit = merge_commit_limit(commit_limit);
    let tree_entry_limit = merge_tree_entry_limit(tree_entry_limit);
    let byte_budget = MergeByteBudget::new(byte_limit);
    let mut commits = 0_usize;
    let mut validated_commits = 0_usize;
    let mut tree_entries = 0_usize;
    let mut validated_tree_entries = 0_usize;
    let mut visiting = BTreeSet::new();
    let mut complete = BTreeMap::new();
    let mut objects = Vec::new();
    let mut pending = vec![MaterializeFrame::Visit {
        oid: head,
        expected: MaterializeObjectKind::Commit,
        head: true,
    }];

    while let Some(frame) = pending.pop() {
        check_merge_worker(&cancelled, deadline)?;
        match frame {
            MaterializeFrame::Visit {
                oid,
                expected,
                head: is_head,
            } => {
                if let Some(kind) = complete.get(&oid).copied() {
                    validate_materialize_kind(kind, expected, is_head)?;
                    continue;
                }
                if !visiting.insert(oid) {
                    return Err(native_error(
                        "corrupt_repository",
                        "materialized object graph contains a cycle",
                    ));
                }

                let destination_header =
                    destination.try_find_header(oid).map_err(diff_read_error)?;
                if let Some(header) = destination_header {
                    validate_materialize_kind(header.kind(), expected, is_head)?;
                }

                let missing = destination_header.is_none();
                let (kind, data) = if let Some(header) = destination_header {
                    if is_head {
                        // Replay still requires the exact source H to exist and checksum correctly.
                        // Its identity proves the destination body must have the same kind and size.
                        let (source_kind, source_data) = load_verified_materialize_object(
                            &source,
                            oid,
                            expected,
                            true,
                            deadline,
                            &cancelled,
                            &byte_budget,
                            None,
                            true,
                        )?;
                        if (header.kind(), header.size()) != (source_kind, source_data.len() as u64)
                        {
                            return Err(native_error(
                                "corrupt_repository",
                                "destination head header differs from the verified source head",
                            ));
                        }
                    }

                    // Existing boundary objects are body-checksummed and traversed as well. That
                    // both detects corrupt objects and repairs a partial destination closure, while
                    // processing their bytes transiently instead of charging retained-copy budget.
                    load_verified_materialize_object(
                        &destination,
                        oid,
                        expected,
                        false,
                        deadline,
                        &cancelled,
                        &byte_budget,
                        Some((header.kind(), header.size())),
                        false,
                    )?
                } else {
                    // Missing source bodies are charged before decode and retained for publication.
                    load_verified_materialize_object(
                        &source,
                        oid,
                        expected,
                        is_head,
                        deadline,
                        &cancelled,
                        &byte_budget,
                        None,
                        true,
                    )?
                };
                let size = u64::try_from(data.len()).map_err(|_| {
                    native_error("merge_byte_limit", "object size does not fit u64")
                })?;

                let children = match kind {
                    gix_object::Kind::Commit => {
                        if validated_commits >= MERGE_COMMIT_LIMIT {
                            return Err(native_error(
                                "commit_limit",
                                "merge-head materialization exceeded the 50,000-commit limit",
                            ));
                        }
                        validated_commits = validated_commits.checked_add(1).ok_or_else(|| {
                            native_error("corrupt_repository", "materialized commit count overflow")
                        })?;
                        if missing {
                            if commits >= commit_limit {
                                return Err(native_error(
                                    "commit_limit",
                                    "merge-head materialization exceeded the 50,000-commit limit",
                                ));
                            }
                            commits = commits.checked_add(1).ok_or_else(|| {
                                native_error(
                                    "corrupt_repository",
                                    "materialized commit count overflow",
                                )
                            })?;
                        }
                        materialize_commit_children(&data, oid.kind())?
                    }
                    gix_object::Kind::Tree => {
                        let before = validated_tree_entries;
                        let children = materialize_tree_children(
                            &data,
                            oid.kind(),
                            &mut validated_tree_entries,
                            MERGE_TREE_ENTRY_LIMIT,
                            deadline,
                            &cancelled,
                        )?;
                        if missing {
                            let added =
                                validated_tree_entries.checked_sub(before).ok_or_else(|| {
                                    native_error(
                                        "corrupt_repository",
                                        "materialized tree-entry count underflow",
                                    )
                                })?;
                            if added > tree_entry_limit.saturating_sub(tree_entries) {
                                return Err(native_error(
                                    "tree_entry_limit",
                                    "merge-head materialization exceeded the 100,000-tree-entry limit",
                                ));
                            }
                            tree_entries = tree_entries.checked_add(added).ok_or_else(|| {
                                native_error(
                                    "corrupt_repository",
                                    "materialized tree-entry count overflow",
                                )
                            })?;
                        }
                        children
                    }
                    gix_object::Kind::Blob => Vec::new(),
                    gix_object::Kind::Tag => {
                        return Err(native_error(
                            "corrupt_repository",
                            "merge-head closure unexpectedly contains a tag",
                        ));
                    }
                };

                let data = if let Some(header) = destination_header {
                    if (header.kind(), header.size()) != (kind, size) {
                        return Err(native_error(
                            "corrupt_repository",
                            "destination object header differs from its verified source object",
                        ));
                    }
                    None
                } else {
                    Some(data)
                };

                pending.push(MaterializeFrame::Finish { oid, kind, data });
                for (child, child_kind) in children.into_iter().rev() {
                    pending.push(MaterializeFrame::Visit {
                        oid: child,
                        expected: child_kind,
                        head: false,
                    });
                }
            }
            MaterializeFrame::Finish { oid, kind, data } => {
                visiting.remove(&oid);
                complete.insert(oid, kind);
                if let Some(data) = data {
                    objects.push((oid, (kind, data)));
                }
            }
        }
    }

    check_merge_worker(&cancelled, deadline)?;
    Ok((head.to_string(), objects))
}

#[allow(clippy::too_many_arguments)]
fn load_verified_materialize_object(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    expected: MaterializeObjectKind,
    head: bool,
    deadline: Instant,
    cancelled: &AtomicBool,
    byte_budget: &MergeByteBudget,
    expected_header: Option<(gix_object::Kind, u64)>,
    charge: bool,
) -> Result<(gix_object::Kind, Vec<u8>), NativeError> {
    check_merge_worker(cancelled, deadline)?;
    let header = match repo.try_find_header(oid).map_err(diff_read_error)? {
        Some(header) => header,
        None => {
            return Err(native_error(
                if head {
                    "commit_not_found"
                } else {
                    "corrupt_repository"
                },
                format_args!("object {oid} was not found"),
            ));
        }
    };
    validate_materialize_kind(header.kind(), expected, head)?;
    if let Some((expected_kind, expected_size)) = expected_header
        && (header.kind(), header.size()) != (expected_kind, expected_size)
    {
        return Err(native_error(
            "corrupt_repository",
            "object header changed between bounded validation steps",
        ));
    }
    if header.size() > MERGE_BYTE_LIMIT {
        return Err(native_error(
            "merge_byte_limit",
            format_args!(
                "object size {} exceeds the {}-byte materialization allocation limit",
                header.size(),
                MERGE_BYTE_LIMIT
            ),
        ));
    }
    if charge {
        byte_budget
            .charge_object(oid, header.kind(), header.size())
            .map_err(|error| native_error("merge_byte_limit", error))?;
    } else {
        byte_budget
            .preflight_object(header.kind(), header.size())
            .map_err(|error| native_error("merge_byte_limit", error))?;
    }
    let size = usize::try_from(header.size())
        .map_err(|_| native_error("merge_byte_limit", "object size does not fit in memory"))?;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(size)
        .map_err(|error| native_error("storage_unavailable", error))?;
    let (kind, actual_size, actual) = {
        let object = match gix_object::Find::try_find(repo, &oid, &mut buffer).map_err(|error| {
            if error_chain_contains_storage_io(error.as_ref()) {
                native_error("storage_unavailable", error)
            } else {
                native_error("corrupt_repository", error)
            }
        })? {
            Some(object) => object,
            None => {
                return Err(native_error(
                    if head {
                        "commit_not_found"
                    } else {
                        "corrupt_repository"
                    },
                    format_args!("object {oid} disappeared during materialization"),
                ));
            }
        };
        validate_materialize_kind(object.kind, expected, head)?;
        let actual = gix_object::compute_hash(repo.object_hash(), object.kind, object.data)
            .map_err(|error| native_error("corrupt_repository", error))?;
        (object.kind, object.data.len(), actual)
    };
    if kind != header.kind() || actual_size != size || buffer.len() != size {
        return Err(native_error(
            "corrupt_repository",
            "decoded object body differs from its bounded header",
        ));
    }
    if actual != oid {
        return Err(native_error(
            "corrupt_repository",
            format_args!("object checksum mismatch: expected {oid}, computed {actual}"),
        ));
    }
    check_merge_worker(cancelled, deadline)?;
    Ok((kind, buffer))
}

fn validate_materialize_kind(
    actual: gix_object::Kind,
    expected: MaterializeObjectKind,
    head: bool,
) -> Result<(), NativeError> {
    let matches = matches!(
        (actual, expected),
        (gix_object::Kind::Commit, MaterializeObjectKind::Commit)
            | (gix_object::Kind::Tree, MaterializeObjectKind::Tree)
            | (gix_object::Kind::Blob, MaterializeObjectKind::Blob)
    );
    if matches {
        Ok(())
    } else {
        Err(native_error(
            if head {
                "commit_not_found"
            } else {
                "corrupt_repository"
            },
            format_args!("materialized object is {actual}, but its edge requires another kind"),
        ))
    }
}

fn materialize_commit_children(
    data: &[u8],
    hash_kind: gix_hash::Kind,
) -> Result<Vec<(gix_hash::ObjectId, MaterializeObjectKind)>, NativeError> {
    let commit = gix_object::CommitRef::from_bytes(data, hash_kind)
        .map_err(|error| native_error("corrupt_repository", error))?;
    let author = commit
        .author()
        .map_err(|error| native_error("corrupt_repository", error))?;
    author
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer = commit
        .committer()
        .map_err(|error| native_error("corrupt_repository", error))?;
    committer
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let mut children = Vec::with_capacity(commit.parents.len().saturating_add(1));
    children.push((commit.tree(), MaterializeObjectKind::Tree));
    children.extend(
        commit
            .parents()
            .map(|parent| (parent, MaterializeObjectKind::Commit)),
    );
    Ok(children)
}

fn materialize_tree_children(
    data: &[u8],
    hash_kind: gix_hash::Kind,
    entries: &mut usize,
    entry_limit: usize,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Vec<(gix_hash::ObjectId, MaterializeObjectKind)>, NativeError> {
    let mut children = Vec::new();
    let mut previous = None;
    for entry in gix_object::TreeRefIter::from_bytes(data, hash_kind) {
        check_merge_worker(cancelled, deadline)?;
        if *entries >= entry_limit {
            return Err(native_error(
                "tree_entry_limit",
                "merge-head materialization exceeded the 100,000-tree-entry limit",
            ));
        }
        *entries = entries.checked_add(1).ok_or_else(|| {
            native_error(
                "corrupt_repository",
                "materialized tree-entry count overflow",
            )
        })?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        validate_tree_entry(&mut previous, entry.filename.as_ref(), entry.mode.value())?;
        let expected = match entry.mode.value() {
            0o040000 => Some(MaterializeObjectKind::Tree),
            0o100644 | 0o100755 | 0o120000 => Some(MaterializeObjectKind::Blob),
            // Gitlinks identify a commit in another repository and are not part of this object DB.
            0o160000 => None,
            _ => unreachable!("validate_tree_entry accepted only known modes"),
        };
        if let Some(expected) = expected {
            children.push((entry.oid.to_owned(), expected));
        }
    }
    Ok(children)
}

fn parse_merge_commit_oid(
    repo: &gix::Repository,
    value: &str,
    byte_budget: &MergeByteBudget,
    deadline: Instant,
) -> Result<gix_hash::ObjectId, NativeError> {
    check_merge_deadline(deadline)?;
    let oid = gix_hash::ObjectId::from_hex(value.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    charge_merge_object(repo, oid, byte_budget)?;
    find_graph_commit(repo, oid, CommitPosition::Tip)?;
    check_merge_deadline(deadline)?;
    Ok(oid)
}

fn merge_commit_tree(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    byte_budget: &MergeByteBudget,
    deadline: Instant,
) -> Result<gix_hash::ObjectId, NativeError> {
    check_merge_deadline(deadline)?;
    charge_merge_object(repo, oid, byte_budget)?;
    let commit = find_graph_commit(repo, oid, CommitPosition::Tip)?;
    let tree = commit
        .decode()
        .map_err(|error| native_error("corrupt_repository", error))?
        .tree();
    check_merge_deadline(deadline)?;
    Ok(tree)
}

fn load_merge_tree<'repo>(
    repo: &'repo gix::Repository,
    oid: gix_hash::ObjectId,
    deadline: Instant,
) -> Result<gix::Tree<'repo>, NativeError> {
    check_merge_deadline(deadline)?;
    let object = repo
        .find_object(oid)
        .map_err(|error| native_error("corrupt_repository", error))?;
    let tree = object
        .try_into_tree()
        .map_err(|error| native_error("corrupt_repository", error))?;
    check_merge_deadline(deadline)?;
    Ok(tree)
}

fn validated_merge_signature(value: NativeSignature) -> Result<gix::actor::Signature, NativeError> {
    let (name, email, seconds, offset_minutes) = value;
    let name = validated_signature_field(name, SIGNATURE_NAME_LIMIT, "name")?;
    let email = validated_signature_field(email, SIGNATURE_EMAIL_LIMIT, "email")?;
    if !(-1439..=1439).contains(&offset_minutes) {
        return Err(native_error(
            "invalid_input",
            "signature offset must be between -1439 and 1439 minutes",
        ));
    }
    Ok(gix::actor::Signature {
        name: name.into(),
        email: email.into(),
        time: gix::date::Time {
            seconds,
            offset: offset_minutes
                .checked_mul(60)
                .ok_or_else(|| native_error("invalid_input", "signature offset overflow"))?,
        },
    })
}

fn validated_signature_field(
    value: Vec<u8>,
    limit: usize,
    field: &str,
) -> Result<String, NativeError> {
    if value.is_empty() || value.len() > limit {
        return Err(native_error(
            "invalid_input",
            format!("signature {field} has an invalid size"),
        ));
    }
    if value
        .iter()
        .any(|byte| matches!(byte, 0 | b'\n' | b'\r' | b'<' | b'>'))
    {
        return Err(native_error(
            "invalid_input",
            format!("signature {field} contains a forbidden byte"),
        ));
    }
    String::from_utf8(value).map_err(|_| {
        native_error(
            "invalid_input",
            format!("signature {field} must be valid UTF-8"),
        )
    })
}

fn validated_merge_message(message: Vec<u8>) -> Result<String, NativeError> {
    if message.len() > MERGE_MESSAGE_LIMIT {
        return Err(native_error(
            "invalid_input",
            "merge commit message exceeds 1 MiB",
        ));
    }
    if message.contains(&0) {
        return Err(native_error(
            "invalid_input",
            "merge commit message contains NUL",
        ));
    }
    String::from_utf8(message)
        .map_err(|_| native_error("invalid_input", "merge commit message must be valid UTF-8"))
}

fn merge_commit_limit(limit: usize) -> usize {
    limit.min(MERGE_COMMIT_LIMIT)
}

fn merge_tree_entry_limit(limit: usize) -> usize {
    limit.min(MERGE_TREE_ENTRY_LIMIT)
}

fn merge_changed_path_limit(limit: usize) -> usize {
    limit.min(MERGE_CHANGED_PATH_LIMIT)
}

fn merge_byte_limit(limit: u64) -> u64 {
    limit.min(MERGE_BYTE_LIMIT)
}

fn merge_scan_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(MERGE_DEADLINE.as_millis() as u64))
}

fn check_merge_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "scan_timeout",
            "merge analysis exceeded the 30-second deadline",
        ))
    } else {
        Ok(())
    }
}

fn check_merge_worker(cancelled: &AtomicBool, deadline: Instant) -> Result<(), NativeError> {
    if cancelled.load(Ordering::Acquire) {
        Err(native_error("scan_timeout", "merge analysis was cancelled"))
    } else {
        check_merge_deadline(deadline)
    }
}

fn usize_to_u64(value: usize, label: &str) -> Result<u64, NativeError> {
    u64::try_from(value)
        .map_err(|_| native_error("corrupt_repository", format!("{label} overflow")))
}

#[rustler::nif(schedule = "DirtyIo")]
fn repository_disk_usage(path: String, deadline_ms: u64) -> Result<u64, NativeError> {
    let deadline = Instant::now() + disk_usage_scan_duration(deadline_ms);
    let repo = open_physical_bare_repository(&path)?;
    let root = std::fs::canonicalize(repo.path())
        .map_err(|error| native_error("storage_unavailable", error))?;
    let root_metadata = std::fs::symlink_metadata(&root)
        .map_err(|error| native_error("storage_unavailable", error))?;
    if !root_metadata.file_type().is_dir() {
        return Err(native_error(
            "invalid_repository",
            "canonical repository root is not a directory",
        ));
    }
    check_disk_usage_deadline(deadline)?;

    let mut pending = vec![root];
    let mut total = 0_u64;
    while let Some(directory) = pending.pop() {
        check_disk_usage_deadline(deadline)?;
        let entries = std::fs::read_dir(&directory)
            .map_err(|error| native_error("storage_unavailable", error))?;

        for entry in entries {
            check_disk_usage_deadline(deadline)?;
            let entry = entry.map_err(|error| native_error("storage_unavailable", error))?;
            let entry_path = entry.path();
            let metadata = std::fs::symlink_metadata(&entry_path)
                .map_err(|error| native_error("storage_unavailable", error))?;
            if metadata.file_type().is_dir() {
                pending.push(entry_path);
            } else {
                total = total.checked_add(metadata.len()).ok_or_else(|| {
                    native_error("corrupt_repository", "repository disk usage overflow")
                })?;
            }
        }
    }
    check_disk_usage_deadline(deadline)?;
    Ok(total)
}

fn check_disk_usage_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "scan_timeout",
            "repository disk usage exceeded its deadline",
        ))
    } else {
        Ok(())
    }
}

fn disk_usage_scan_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(DISK_USAGE_SCAN_DEADLINE.as_millis() as u64))
}

#[rustler::nif(schedule = "DirtyIo")]
fn is_ancestor(
    path: String,
    ancestor_oid: String,
    descendant_oid: String,
    commit_limit: usize,
    deadline_ms: u64,
) -> Result<bool, NativeError> {
    let deadline = Instant::now() + cas_duration(deadline_ms);
    check_cas_deadline(deadline)?;

    let ancestor = parse_cas_oid(&ancestor_oid)?;
    let descendant = parse_cas_oid(&descendant_oid)?;
    let repo = open_physical_bare_repository(&path)?;

    find_cas_commit(&repo, ancestor, "ancestor")?;
    find_cas_commit(&repo, descendant, "descendant")?;

    cas_is_ancestor(
        &repo,
        ancestor,
        descendant,
        cas_commit_limit(commit_limit),
        deadline,
    )
}

#[rustler::nif(schedule = "DirtyIo")]
fn compare_and_swap_ref(
    path: String,
    full_ref: String,
    expected_oid: Option<String>,
    proposed_oid: String,
    mode: String,
    commit_limit: usize,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    compare_and_swap_ref_impl_with_limit(
        path,
        full_ref,
        expected_oid,
        proposed_oid,
        mode,
        commit_limit,
        deadline_ms,
    )
}

#[cfg(test)]
fn compare_and_swap_ref_impl(
    path: String,
    full_ref: String,
    expected_oid: Option<String>,
    proposed_oid: String,
    mode: String,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    compare_and_swap_ref_impl_with_limit(
        path,
        full_ref,
        expected_oid,
        proposed_oid,
        mode,
        CAS_COMMIT_VISIT_LIMIT,
        deadline_ms,
    )
}

fn compare_and_swap_ref_impl_with_limit(
    path: String,
    full_ref: String,
    expected_oid: Option<String>,
    proposed_oid: String,
    mode: String,
    commit_limit: usize,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    compare_and_swap_ref_impl_with_precommit(
        path,
        full_ref,
        expected_oid,
        proposed_oid,
        mode,
        commit_limit,
        deadline_ms,
        || {},
    )
}

fn compare_and_swap_ref_impl_with_precommit<F>(
    path: String,
    full_ref: String,
    expected_oid: Option<String>,
    proposed_oid: String,
    mode: String,
    commit_limit: usize,
    deadline_ms: u64,
    before_final_deadline_check: F,
) -> Result<String, NativeError>
where
    F: FnOnce(),
{
    let deadline = Instant::now() + cas_duration(deadline_ms);
    check_cas_deadline(deadline)?;

    if mode != "fast_forward" {
        return Err(native_error(
            "invalid_input",
            "only fast_forward ref updates are supported",
        ));
    }

    let full_ref = validated_cas_ref_name(&full_ref)?;
    let full_ref_for_error = full_ref.to_string();
    let proposed_id = parse_cas_oid(&proposed_oid)?;
    let expected_id = expected_oid.as_deref().map(parse_cas_oid).transpose()?;
    let repo = open_physical_bare_repository(&path)?;
    // gix validates a ref's previous value before it acquires that ref's transaction lock. This
    // repository-scoped filesystem marker closes that window between CAS invocations, including
    // invocations in other OS processes. Callers still use the repository writer fence to exclude
    // non-CAS writers such as receive-pack.
    let _cas_lock = acquire_cas_file_lock(&repo, deadline)?;

    if full_ref_for_error.starts_with("refs/tags/") {
        find_cas_object(&repo, proposed_id, "proposed")?;
    } else {
        find_cas_commit(&repo, proposed_id, "proposed")?;
    }

    let actual = direct_ref_target(&repo, full_ref.as_bstr())?;
    let previous = match (expected_id, actual) {
        (None, DirectRefTarget::Missing) => {
            ensure_no_ref_namespace_conflict(&repo, &full_ref_for_error, deadline)?;
            gix_ref::transaction::PreviousValue::MustNotExist
        }
        (None, DirectRefTarget::Object(_) | DirectRefTarget::Symbolic) => {
            return Err(native_error("ref_exists", "reference already exists"));
        }
        (Some(expected), DirectRefTarget::Object(actual)) if expected == actual => {
            if full_ref_for_error.starts_with("refs/tags/") {
                return Err(native_error("ref_exists", "tags are create-only"));
            }
            find_cas_commit(&repo, expected, "expected")?;

            if !cas_is_ancestor(
                &repo,
                expected,
                proposed_id,
                cas_commit_limit(commit_limit),
                deadline,
            )? {
                return Err(native_error(
                    "non_fast_forward",
                    "proposed target is not a descendant of the expected target",
                ));
            }

            gix_ref::transaction::PreviousValue::MustExistAndMatch(gix_ref::Target::Object(
                expected,
            ))
        }
        (Some(_), DirectRefTarget::Missing | DirectRefTarget::Symbolic) => {
            return Err(native_error(
                "stale_ref",
                "reference no longer has the expected target",
            ));
        }
        (Some(_), DirectRefTarget::Object(_)) => {
            return Err(native_error("stale_ref", "reference target has changed"));
        }
    };

    let edit = gix_ref::transaction::RefEdit {
        change: gix_ref::transaction::Change::Update {
            log: gix_ref::transaction::LogChange {
                mode: gix_ref::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: format!("fornacast: compare-and-swap {full_ref}").into(),
            },
            expected: previous,
            new: gix_ref::Target::Object(proposed_id),
        },
        name: full_ref,
        deref: false,
    };

    check_cas_deadline(deadline)?;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let lock_failure = gix::lock::acquire::Fail::from(remaining);
    let transaction = repo
        .refs
        .transaction()
        .prepare([edit], lock_failure, lock_failure)
        .map_err(|error| {
            classify_cas_prepare_error(&repo, &full_ref_for_error, expected_id, &error)
        })?;

    let committer = repo
        .committer()
        .transpose()
        .map_err(|error| native_error("invalid_repository", error))?;
    before_final_deadline_check();
    check_cas_deadline(deadline)?;
    transaction.commit(committer).map_err(|error| {
        classify_cas_transaction_error(&repo, &full_ref_for_error, expected_id, &error)
    })?;

    Ok(proposed_id.to_string())
}

#[rustler::nif(schedule = "DirtyIo")]
fn compare_and_delete_ref(
    path: String,
    full_ref: String,
    expected_oid: String,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    let full_ref = validated_cas_ref_name(&full_ref)?;
    compare_and_delete_validated_ref(path, full_ref, expected_oid, deadline_ms)
}

#[rustler::nif(schedule = "DirtyIo")]
fn compare_and_swap_tracking_ref(
    path: String,
    namespace: String,
    source_ref: String,
    expected_oid: Option<String>,
    proposed_oid: String,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    let (full_ref, kind) = validated_tracking_ref_name(&namespace, &source_ref)?;
    compare_and_swap_validated_tracking_ref(
        path,
        full_ref,
        kind,
        expected_oid,
        proposed_oid,
        deadline_ms,
    )
}

#[rustler::nif(schedule = "DirtyIo")]
fn compare_and_delete_tracking_ref(
    path: String,
    namespace: String,
    source_ref: String,
    expected_oid: String,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    let (full_ref, _kind) = validated_tracking_ref_name(&namespace, &source_ref)?;
    compare_and_delete_validated_ref(path, full_ref, expected_oid, deadline_ms)
}

fn compare_and_swap_validated_tracking_ref(
    path: String,
    full_ref: gix_ref::FullName,
    kind: TrackingRefKind,
    expected_oid: Option<String>,
    proposed_oid: String,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    let deadline = Instant::now() + cas_duration(deadline_ms);
    check_cas_deadline(deadline)?;

    let expected = expected_oid.as_deref().map(parse_cas_oid).transpose()?;
    let proposed = parse_cas_oid(&proposed_oid)?;
    let full_ref_for_error = full_ref.to_string();
    let repo = open_physical_bare_repository(&path)?;
    let _cas_lock = acquire_cas_file_lock(&repo, deadline)?;

    match kind {
        TrackingRefKind::Branch => {
            find_cas_commit(&repo, proposed, "proposed")?;
        }
        TrackingRefKind::Tag => {
            find_cas_object(&repo, proposed, "proposed")?;
        }
    }

    let previous = match (expected, direct_ref_target(&repo, full_ref.as_bstr())?) {
        (None, DirectRefTarget::Missing) => {
            ensure_no_ref_namespace_conflict(&repo, &full_ref_for_error, deadline)?;
            gix_ref::transaction::PreviousValue::MustNotExist
        }
        (None, DirectRefTarget::Object(_) | DirectRefTarget::Symbolic) => {
            return Err(native_error(
                "ref_exists",
                "tracking reference already exists",
            ));
        }
        (Some(expected), DirectRefTarget::Object(actual)) if actual == expected => {
            gix_ref::transaction::PreviousValue::MustExistAndMatch(gix_ref::Target::Object(
                expected,
            ))
        }
        (
            Some(_),
            DirectRefTarget::Missing | DirectRefTarget::Symbolic | DirectRefTarget::Object(_),
        ) => {
            return Err(native_error(
                "stale_ref",
                "tracking reference no longer has the expected target",
            ));
        }
    };

    ensure_internal_refs_hidden(&repo, deadline)?;

    let edit = gix_ref::transaction::RefEdit {
        change: gix_ref::transaction::Change::Update {
            log: gix_ref::transaction::LogChange {
                mode: gix_ref::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: format!("fornacast: track {full_ref}").into(),
            },
            expected: previous,
            new: gix_ref::Target::Object(proposed),
        },
        name: full_ref,
        deref: false,
    };

    check_cas_deadline(deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let lock_failure = gix::lock::acquire::Fail::from(remaining);
    let transaction = repo
        .refs
        .transaction()
        .prepare([edit], lock_failure, lock_failure)
        .map_err(|error| {
            classify_cas_prepare_error(&repo, &full_ref_for_error, expected, &error)
        })?;

    let committer = repo
        .committer()
        .transpose()
        .map_err(|error| native_error("invalid_repository", error))?;
    check_cas_deadline(deadline)?;
    transaction.commit(committer).map_err(|error| {
        classify_cas_transaction_error(&repo, &full_ref_for_error, expected, &error)
    })?;

    Ok(proposed.to_string())
}

fn ensure_internal_refs_hidden(
    repo: &gix::Repository,
    deadline: Instant,
) -> Result<(), NativeError> {
    const HIDE_REFS_KEY: &str = "transfer.hideRefs";
    const HIDE_REFS_VALUE: &str = "refs/fornacast/";

    check_cas_deadline(deadline)?;
    let config_path = repo.path().join("config");
    let remaining = deadline.saturating_duration_since(Instant::now());
    let mut lock = gix_lock::File::acquire_to_update_resource(
        &config_path,
        gix_lock::acquire::Fail::from(remaining),
        Some(repo.path().to_path_buf()),
    )
    .map_err(|error| match error {
        gix_lock::acquire::Error::PermanentlyLocked { .. } => native_error(
            "ref_timeout",
            "tracking-ref configuration exceeded its deadline waiting for the config lock",
        ),
        gix_lock::acquire::Error::Io(error) => native_error("storage_unavailable", error),
    })?;

    let mut config =
        gix_config::File::from_path_no_includes(config_path, gix_config::Source::Local)
            .map_err(|error| native_error("storage_unavailable", error))?;

    if config.raw_values(HIDE_REFS_KEY).is_ok_and(|values| {
        values
            .iter()
            .any(|value| value.as_ref() == HIDE_REFS_VALUE.as_bytes())
    }) {
        return Ok(());
    }

    config
        .set_raw_value(HIDE_REFS_KEY, HIDE_REFS_VALUE)
        .map_err(|error| native_error("storage_unavailable", error))?;

    check_cas_deadline(deadline)?;
    config
        .write_to(&mut lock)
        .map_err(|error| native_error("storage_unavailable", error))?;
    check_cas_deadline(deadline)?;
    lock.commit()
        .map_err(|error| native_error("storage_unavailable", error))?;
    check_cas_deadline(deadline)
}

fn compare_and_delete_validated_ref(
    path: String,
    full_ref: gix_ref::FullName,
    expected_oid: String,
    deadline_ms: u64,
) -> Result<String, NativeError> {
    let deadline = Instant::now() + cas_duration(deadline_ms);
    check_cas_deadline(deadline)?;

    let expected = parse_cas_oid(&expected_oid)?;
    let full_ref_for_error = full_ref.to_string();
    let repo = open_physical_bare_repository(&path)?;
    let _cas_lock = acquire_cas_file_lock(&repo, deadline)?;

    match direct_ref_target(&repo, full_ref.as_bstr())? {
        DirectRefTarget::Object(actual) if actual == expected => {}
        DirectRefTarget::Missing | DirectRefTarget::Symbolic | DirectRefTarget::Object(_) => {
            return Err(native_error(
                "stale_ref",
                "reference no longer has the expected target",
            ));
        }
    }

    let edit = gix_ref::transaction::RefEdit {
        change: gix_ref::transaction::Change::Delete {
            expected: gix_ref::transaction::PreviousValue::MustExistAndMatch(
                gix_ref::Target::Object(expected),
            ),
            log: gix_ref::transaction::RefLog::AndReference,
        },
        name: full_ref,
        deref: false,
    };

    check_cas_deadline(deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let lock_failure = gix::lock::acquire::Fail::from(remaining);
    let transaction = repo
        .refs
        .transaction()
        .prepare([edit], lock_failure, lock_failure)
        .map_err(|error| {
            classify_cas_prepare_error(&repo, &full_ref_for_error, Some(expected), &error)
        })?;

    let committer = repo
        .committer()
        .transpose()
        .map_err(|error| native_error("invalid_repository", error))?;
    check_cas_deadline(deadline)?;
    transaction.commit(committer).map_err(|error| {
        classify_cas_transaction_error(&repo, &full_ref_for_error, Some(expected), &error)
    })?;

    Ok(expected.to_string())
}

fn ensure_no_ref_namespace_conflict(
    repo: &gix::Repository,
    full_ref: &str,
    deadline: Instant,
) -> Result<(), NativeError> {
    let namespace_len = if full_ref.starts_with("refs/heads/") {
        "refs/heads/".len()
    } else {
        "refs/tags/".len()
    };

    for (offset, byte) in full_ref.as_bytes()[namespace_len..].iter().enumerate() {
        check_cas_deadline(deadline)?;
        if *byte == b'/' {
            let prefix = &full_ref.as_bytes()[..namespace_len + offset];
            if !matches!(direct_ref_target(repo, prefix)?, DirectRefTarget::Missing) {
                return Err(native_error(
                    "ref_exists",
                    "reference namespace prefix already exists",
                ));
            }
        }
    }

    let descendant_prefix = format!("{full_ref}/");
    let references = repo
        .references()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let refs = references
        .all()
        .map_err(|error| native_error("corrupt_repository", error))?;
    for reference in refs {
        check_cas_deadline(deadline)?;
        let reference = reference.map_err(|error| native_error("corrupt_repository", error))?;
        if reference
            .name()
            .as_bstr()
            .starts_with_str(&descendant_prefix)
        {
            return Err(native_error(
                "ref_exists",
                "reference namespace descendant already exists",
            ));
        }
    }

    Ok(())
}

fn validated_cas_ref_name(full_ref: &str) -> Result<gix_ref::FullName, NativeError> {
    let allowed_namespace = full_ref
        .strip_prefix("refs/heads/")
        .or_else(|| full_ref.strip_prefix("refs/tags/"));

    if allowed_namespace.is_none_or(str::is_empty) {
        return Err(native_error(
            "invalid_ref",
            "reference must be a canonical full branch or tag ref",
        ));
    }

    gix_ref::FullName::try_from(full_ref).map_err(|error| native_error("invalid_ref", error))
}

fn parse_cas_oid(oid: &str) -> Result<gix_hash::ObjectId, NativeError> {
    if oid.len() != 40 || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(native_error(
            "invalid_oid",
            "object id must be 40 hexadecimal characters",
        ));
    }

    if oid.bytes().all(|byte| byte == b'0') {
        return Err(native_error(
            "invalid_oid",
            "reference deletion is not supported",
        ));
    }

    gix_hash::ObjectId::from_hex(oid.as_bytes()).map_err(|error| native_error("invalid_oid", error))
}

fn cas_is_ancestor(
    repo: &gix::Repository,
    ancestor: gix_hash::ObjectId,
    tip: gix_hash::ObjectId,
    commit_limit: usize,
    deadline: Instant,
) -> Result<bool, NativeError> {
    if ancestor == tip {
        return Ok(true);
    }

    let walk = repo.rev_walk([tip]).all().map_err(diff_read_error)?;

    for (index, info) in walk.enumerate() {
        check_cas_deadline(deadline)?;
        if index >= commit_limit {
            return Err(native_error(
                "commit_limit",
                "reference ancestry exceeded the commit visit limit",
            ));
        }
        if info.map_err(diff_read_error)?.id == ancestor {
            return Ok(true);
        }
    }

    Ok(false)
}

fn cas_commit_limit(commit_limit: usize) -> usize {
    commit_limit.min(CAS_COMMIT_VISIT_LIMIT)
}

fn find_cas_commit<'repo>(
    repo: &'repo gix::Repository,
    oid: gix_hash::ObjectId,
    position: &str,
) -> Result<gix::Commit<'repo>, NativeError> {
    let object = match repo.find_object(oid) {
        Ok(object) => object,
        Err(gix_object::find::existing::Error::NotFound { .. }) => {
            return Err(native_error(
                "target_not_commit",
                format!("{position} target must be an existing commit"),
            ));
        }
        Err(gix_object::find::existing::Error::Find(error)) => {
            let kind = if error_chain_contains_storage_io(error.as_ref()) {
                "storage_unavailable"
            } else {
                "corrupt_repository"
            };
            return Err(native_error(kind, error));
        }
    };

    object.try_into_commit().map_err(|_| {
        native_error(
            "target_not_commit",
            format!("{position} target must be a commit"),
        )
    })
}

fn find_cas_object(
    repo: &gix::Repository,
    oid: gix_hash::ObjectId,
    position: &str,
) -> Result<(), NativeError> {
    match repo.find_object(oid) {
        Ok(_object) => Ok(()),
        Err(gix_object::find::existing::Error::NotFound { .. }) => Err(native_error(
            "target_not_commit",
            format!("{position} target must be an existing object"),
        )),
        Err(gix_object::find::existing::Error::Find(error)) => {
            let kind = if error_chain_contains_storage_io(error.as_ref()) {
                "storage_unavailable"
            } else {
                "corrupt_repository"
            };
            Err(native_error(kind, error))
        }
    }
}

fn classify_cas_prepare_error(
    repo: &gix::Repository,
    full_ref: &str,
    expected: Option<gix_hash::ObjectId>,
    error: &gix_ref::file::transaction::prepare::Error,
) -> NativeError {
    use gix::lock::acquire::Error::PermanentlyLocked;
    use gix_ref::file::transaction::prepare::Error::{LockAcquire, PackedTransactionAcquire};

    if matches!(
        error,
        LockAcquire {
            source: PermanentlyLocked { .. },
            ..
        } | PackedTransactionAcquire(PermanentlyLocked { .. })
    ) {
        native_error(
            "ref_timeout",
            "reference update exceeded its deadline waiting for a Git reference lock",
        )
    } else {
        classify_cas_transaction_error(repo, full_ref, expected, error)
    }
}

fn classify_cas_transaction_error(
    repo: &gix::Repository,
    full_ref: &str,
    expected: Option<gix_hash::ObjectId>,
    transaction_error: &impl std::fmt::Display,
) -> NativeError {
    let actual = match direct_ref_target(repo, full_ref.as_bytes()) {
        Ok(actual) => actual,
        Err(read_error) => return read_error,
    };
    let detail = format!("reference transaction failed: {transaction_error}");

    match (expected, actual) {
        (None, DirectRefTarget::Object(_) | DirectRefTarget::Symbolic) => {
            native_error("ref_exists", detail)
        }
        (Some(expected), DirectRefTarget::Object(actual)) if expected == actual => {
            native_error("storage_unavailable", detail)
        }
        (Some(_), _) => native_error("stale_ref", detail),
        (None, DirectRefTarget::Missing) => native_error("storage_unavailable", detail),
    }
}

fn check_cas_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "ref_timeout",
            "reference update exceeded its deadline",
        ))
    } else {
        Ok(())
    }
}

fn acquire_cas_file_lock(
    repo: &gix::Repository,
    deadline: Instant,
) -> Result<CasFileLock, NativeError> {
    let guard_path = repo.path().join("fornacast-ref-cas.guard");
    let guard = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&guard_path)
        .map_err(|error| native_error("storage_unavailable", error))?;

    loop {
        check_cas_deadline(deadline)?;
        match guard.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(native_error("storage_unavailable", error));
            }
        }
    }

    let resource = repo.path().join("fornacast-ref-cas");
    let marker_path = repo.path().join("fornacast-ref-cas.lock");
    cleanup_stale_cas_quarantines(repo, deadline)?;

    loop {
        check_cas_deadline(deadline)?;
        match gix::lock::Marker::acquire_to_hold_resource(
            &resource,
            gix::lock::acquire::Fail::Immediately,
            Some(repo.path().to_path_buf()),
        ) {
            Ok(marker) => {
                return Ok(CasFileLock {
                    _guard: guard,
                    _marker: marker,
                });
            }
            Err(gix::lock::acquire::Error::PermanentlyLocked { .. }) => {
                if reclaim_stale_cas_marker(&marker_path)? {
                    continue;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(gix::lock::acquire::Error::Io(error)) => {
                return Err(native_error("storage_unavailable", error));
            }
        }
    }
}

fn reclaim_stale_cas_marker(marker_path: &Path) -> Result<bool, NativeError> {
    let observed = match std::fs::metadata(marker_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(native_error("storage_unavailable", error)),
    };

    if !cas_lock_metadata_is_stale(&observed)? {
        return Ok(false);
    }
    // Without stable filesystem identity, size and timestamps cannot distinguish a stale
    // zero-byte marker from a same-shaped live replacement. Refuse automatic reclamation and let
    // the caller receive the bounded ref timeout so an operator can inspect/remove it safely.
    if !automatic_stale_reclamation_supported() {
        return Ok(false);
    }

    let quarantine_id = CAS_QUARANTINE_ID.fetch_add(1, Ordering::Relaxed);
    let quarantine = marker_path.with_file_name(format!(
        "fornacast-ref-cas.quarantine-{}-{quarantine_id}",
        std::process::id()
    ));
    match std::fs::rename(marker_path, &quarantine) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(native_error("storage_unavailable", error)),
    }

    let quarantined = std::fs::metadata(&quarantine)
        .map_err(|error| native_error("storage_unavailable", error))?;
    if !same_file_identity(&observed, &quarantined) {
        if std::fs::hard_link(&quarantine, marker_path).is_ok() {
            let _ = std::fs::remove_file(&quarantine);
        }
        return Err(native_error(
            "storage_unavailable",
            "CAS marker changed during stale-lock quarantine",
        ));
    }

    std::fs::remove_file(&quarantine)
        .map_err(|error| native_error("storage_unavailable", error))?;
    Ok(true)
}

fn cleanup_stale_cas_quarantines(
    repo: &gix::Repository,
    deadline: Instant,
) -> Result<(), NativeError> {
    for entry in std::fs::read_dir(repo.path())
        .map_err(|error| native_error("storage_unavailable", error))?
    {
        check_cas_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("storage_unavailable", error))?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("fornacast-ref-cas.quarantine-")
        {
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|error| native_error("storage_unavailable", error))?;
        if cas_lock_metadata_is_stale(&metadata)? {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(native_error("storage_unavailable", error)),
            }
        }
    }
    Ok(())
}

fn cas_lock_metadata_is_stale(metadata: &std::fs::Metadata) -> Result<bool, NativeError> {
    let modified = metadata
        .modified()
        .map_err(|error| native_error("storage_unavailable", error))?;
    Ok(std::time::SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO)
        >= REF_UPDATE_DEADLINE)
}

fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    stable_file_identities_match(stable_file_identity(left), stable_file_identity(right))
}

fn stable_file_identities_match(left: Option<(u64, u64)>, right: Option<(u64, u64)>) -> bool {
    matches!((left, right), (Some(left), Some(right)) if left == right)
}

#[cfg(unix)]
fn stable_file_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn stable_file_identity(_metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn automatic_stale_reclamation_supported() -> bool {
    cfg!(unix)
}

fn cas_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(REF_UPDATE_DEADLINE.as_millis() as u64))
}

#[rustler::nif(schedule = "DirtyIo")]
fn pack_objects<'env>(
    env: rustler::Env<'env>,
    path: String,
    wants: Vec<String>,
) -> Result<rustler::Binary<'env>, String> {
    let repo = gix::open(Path::new(&path)).map_err(to_error)?;
    let mut queue = Vec::new();

    for oid in wants {
        queue.push(parse_object_id(&oid)?);
    }

    let objects = collect_reachable_objects(&repo, queue)?;
    let pack = encode_pack(objects)?;
    let mut binary = rustler::OwnedBinary::new(pack.len())
        .ok_or_else(|| "failed to allocate pack binary".to_string())?;

    binary.as_mut_slice().copy_from_slice(&pack);
    Ok(binary.release(env))
}

#[rustler::nif(schedule = "DirtyIo")]
fn receive_pack(
    path: String,
    pack: rustler::Binary<'_>,
    commands: Vec<NativeReceiveCommand>,
) -> Result<Vec<NativeReceiveStatus>, String> {
    let commands = parse_receive_commands(commands)?;
    let keep_path = ingest_received_pack(&path, pack.as_slice())?;
    let repo = gix::open(Path::new(&path)).map_err(to_error)?;
    let validation = validate_receive_commands(&repo, &commands);

    match validation {
        Ok(edits) => {
            if !edits.is_empty() {
                if let Err(error) = repo.edit_references(edits) {
                    let _ = remove_keep_file(keep_path);
                    return Err(to_error(error));
                }
            }

            remove_keep_file(keep_path)?;
            Ok(commands
                .iter()
                .map(|command| (command.ref_name.clone(), "ok".to_string(), String::new()))
                .collect())
        }
        Err(statuses) => {
            remove_keep_file(keep_path)?;
            Ok(statuses)
        }
    }
}

fn parse_receive_commands(
    commands: Vec<NativeReceiveCommand>,
) -> Result<Vec<ReceiveCommand>, String> {
    commands
        .into_iter()
        .map(|(old, new, ref_name)| {
            if !valid_receive_oid(&old) || !valid_receive_oid(&new) {
                return Err("invalid object id".to_string());
            }

            if ref_name.contains('\0') || ref_name.contains('\n') {
                return Err("invalid reference name".to_string());
            }

            Ok(ReceiveCommand {
                old: old.to_ascii_lowercase(),
                new: new.to_ascii_lowercase(),
                ref_name,
            })
        })
        .collect()
}

fn valid_receive_oid(oid: &str) -> bool {
    oid.len() == 40 && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn ingest_received_pack(path: &str, pack: &[u8]) -> Result<Option<PathBuf>, String> {
    if pack.is_empty() {
        return Ok(None);
    }

    let repo = gix::open(Path::new(path)).map_err(to_error)?;
    let pack_dir = repo.objects.store_ref().path().join("pack");
    std::fs::create_dir_all(&pack_dir).map_err(to_error)?;

    let mut reader = Cursor::new(pack);
    let mut progress = gix_features::progress::Discard;
    let should_interrupt = AtomicBool::new(false);
    let options = gix_pack::bundle::write::Options {
        thread_limit: Some(1),
        iteration_mode: gix_pack::data::input::Mode::Verify,
        index_version: Default::default(),
        object_hash: repo.object_hash(),
    };
    let thin_pack_lookup = Box::new({
        let repo = repo.clone();
        repo.objects
    });

    let outcome = gix_pack::Bundle::write_to_directory(
        &mut reader,
        Some(&pack_dir),
        &mut progress,
        &should_interrupt,
        Some(thin_pack_lookup),
        options,
    )
    .map_err(to_error)?;

    Ok(outcome.keep_path)
}

fn remove_keep_file(path: Option<PathBuf>) -> Result<(), String> {
    if let Some(path) = path {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(to_error(error)),
        }
    } else {
        Ok(())
    }
}

fn validate_receive_commands(
    repo: &gix::Repository,
    commands: &[ReceiveCommand],
) -> Result<Vec<gix_ref::transaction::RefEdit>, Vec<NativeReceiveStatus>> {
    let mut seen = BTreeSet::new();
    let mut plans = Vec::new();
    let mut errors = Vec::new();

    for command in commands {
        let result = if !seen.insert(command.ref_name.clone()) {
            Err("multiple updates for the same reference are not supported".to_string())
        } else {
            validate_receive_command(repo, command)
        };

        match result {
            Ok(edit) => {
                plans.push(edit);
                errors.push(None);
            }
            Err(message) => {
                errors.push(Some(message));
            }
        }
    }

    if errors.iter().any(Option::is_some) {
        Err(commands
            .iter()
            .zip(errors)
            .map(|(command, error)| {
                (
                    command.ref_name.clone(),
                    "ng".to_string(),
                    error.unwrap_or_else(|| "atomic push rejected".to_string()),
                )
            })
            .collect())
    } else {
        Ok(plans)
    }
}

fn validate_receive_command(
    repo: &gix::Repository,
    command: &ReceiveCommand,
) -> Result<gix_ref::transaction::RefEdit, String> {
    if is_zero_oid(&command.new) {
        return Err("deletions are not supported in this Fornacast release".to_string());
    }

    if command.ref_name.starts_with("refs/heads/") {
        branch_update(repo, command)
    } else if command.ref_name.starts_with("refs/tags/") {
        tag_update(repo, command)
    } else {
        Err("only branch and tag refs are supported".to_string())
    }
}

fn branch_update(
    repo: &gix::Repository,
    command: &ReceiveCommand,
) -> Result<gix_ref::transaction::RefEdit, String> {
    let new_id = parse_object_id(&command.new)?;
    repo.find_commit(new_id)
        .map_err(|_| "branch target must be a commit".to_string())?;

    let expected = if is_zero_oid(&command.old) {
        if current_ref_target(repo, &command.ref_name)?.is_some() {
            return Err("reference already exists".to_string());
        }

        gix_ref::transaction::PreviousValue::MustNotExist
    } else {
        let old_id = parse_object_id(&command.old)?;

        match current_ref_target(repo, &command.ref_name)? {
            Some(actual) if actual == old_id => {}
            Some(_) => return Err("stale reference update".to_string()),
            None => return Err("reference does not exist".to_string()),
        }

        repo.find_commit(old_id)
            .map_err(|_| "existing branch target must be a commit".to_string())?;

        if !is_ancestor(repo, old_id, new_id)? {
            return Err("non-fast-forward updates are not supported".to_string());
        }

        gix_ref::transaction::PreviousValue::MustExistAndMatch(gix_ref::Target::Object(old_id))
    };

    update_ref_edit(command, new_id, expected)
}

fn tag_update(
    repo: &gix::Repository,
    command: &ReceiveCommand,
) -> Result<gix_ref::transaction::RefEdit, String> {
    if !is_zero_oid(&command.old) {
        return Err("tag updates are not supported in this Fornacast release".to_string());
    }

    if current_ref_target(repo, &command.ref_name)?.is_some() {
        return Err("reference already exists".to_string());
    }

    let new_id = parse_object_id(&command.new)?;
    repo.find_object(new_id)
        .map_err(|_| "tag target object is missing".to_string())?;

    update_ref_edit(
        command,
        new_id,
        gix_ref::transaction::PreviousValue::MustNotExist,
    )
}

fn update_ref_edit(
    command: &ReceiveCommand,
    new_id: gix_hash::ObjectId,
    expected: gix_ref::transaction::PreviousValue,
) -> Result<gix_ref::transaction::RefEdit, String> {
    Ok(gix_ref::transaction::RefEdit {
        change: gix_ref::transaction::Change::Update {
            log: gix_ref::transaction::LogChange {
                mode: gix_ref::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: format!("push: {}", command.ref_name).into(),
            },
            expected,
            new: gix_ref::Target::Object(new_id),
        },
        name: command.ref_name.clone().try_into().map_err(to_error)?,
        deref: false,
    })
}

fn current_ref_target(
    repo: &gix::Repository,
    ref_name: &str,
) -> Result<Option<gix_hash::ObjectId>, String> {
    match repo.try_find_reference(ref_name).map_err(to_error)? {
        Some(reference) => Ok(reference.try_id().map(|id| id.detach())),
        None => Ok(None),
    }
}

fn is_ancestor(
    repo: &gix::Repository,
    ancestor: gix_hash::ObjectId,
    tip: gix_hash::ObjectId,
) -> Result<bool, String> {
    if ancestor == tip {
        return Ok(true);
    }

    let walk = repo.rev_walk([tip]).all().map_err(to_error)?;

    for info in walk {
        if info.map_err(to_error)?.id == ancestor {
            return Ok(true);
        }
    }

    Ok(false)
}

fn is_zero_oid(oid: &str) -> bool {
    oid.bytes().all(|byte| byte == b'0')
}

fn collect_reachable_objects(
    repo: &gix::Repository,
    mut queue: Vec<gix_hash::ObjectId>,
) -> Result<Vec<PackObject>, String> {
    let mut seen = BTreeSet::new();
    let mut objects = Vec::new();

    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }

        let object = repo.find_object(id).map_err(to_error)?;
        let kind = object.kind;
        let data = object.data.clone();

        enqueue_children(kind, id, &data, &mut queue)?;
        objects.push(PackObject { kind, data });
    }

    Ok(objects)
}

fn enqueue_children(
    kind: gix_object::Kind,
    id: gix_hash::ObjectId,
    data: &[u8],
    queue: &mut Vec<gix_hash::ObjectId>,
) -> Result<(), String> {
    match kind {
        gix_object::Kind::Commit => {
            let mut commit = gix_object::CommitRefIter::from_bytes(data, id.kind());
            queue.push(commit.tree_id().map_err(to_error)?);

            queue.extend(gix_object::CommitRefIter::from_bytes(data, id.kind()).parent_ids());
        }
        gix_object::Kind::Tree => {
            for entry in gix_object::TreeRefIter::from_bytes(data, id.kind()) {
                let entry = entry.map_err(to_error)?;

                match entry.mode.kind() {
                    gix_object::tree::EntryKind::Tree
                    | gix_object::tree::EntryKind::Blob
                    | gix_object::tree::EntryKind::BlobExecutable
                    | gix_object::tree::EntryKind::Link => queue.push(entry.oid.to_owned()),
                    gix_object::tree::EntryKind::Commit => {}
                }
            }
        }
        gix_object::Kind::Tag => {
            let target_id = gix_object::TagRefIter::from_bytes(data, id.kind())
                .target_id()
                .map_err(to_error)?;
            queue.push(target_id);
        }
        gix_object::Kind::Blob => {}
    }

    Ok(())
}

fn encode_pack(objects: Vec<PackObject>) -> Result<Vec<u8>, String> {
    let count =
        u32::try_from(objects.len()).map_err(|_| "too many objects for pack".to_string())?;
    let mut pack = Vec::new();

    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&count.to_be_bytes());

    for object in objects {
        write_pack_object_header(
            &mut pack,
            object_type_id(object.kind)?,
            object.data.len() as u64,
        );
        pack.extend(compress_pack_object(&object.data)?);
    }

    let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
    hasher.update(&pack);
    let digest = hasher.try_finalize().map_err(to_error)?;
    pack.extend_from_slice(digest.as_slice());

    Ok(pack)
}

fn write_pack_object_header(pack: &mut Vec<u8>, type_id: u8, mut size: u64) {
    let mut first = ((type_id & 0b111) << 4) | ((size as u8) & 0b1111);
    size >>= 4;

    if size != 0 {
        first |= 0b1000_0000;
    }

    pack.push(first);

    while size != 0 {
        let mut byte = (size as u8) & 0b0111_1111;
        size >>= 7;

        if size != 0 {
            byte |= 0b1000_0000;
        }

        pack.push(byte);
    }
}

fn object_type_id(kind: gix_object::Kind) -> Result<u8, String> {
    match kind {
        gix_object::Kind::Commit => Ok(1),
        gix_object::Kind::Tree => Ok(2),
        gix_object::Kind::Blob => Ok(3),
        gix_object::Kind::Tag => Ok(4),
    }
}

fn compress_pack_object(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut output = gix_features::zlib::stream::deflate::Write::new(Vec::new());
    std::io::copy(&mut &*data, &mut output).map_err(to_error)?;
    output.flush().map_err(to_error)?;
    Ok(output.into_inner())
}

fn parse_object_id(oid: &str) -> Result<gix_hash::ObjectId, String> {
    if oid.len() != 40 || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("invalid object id".to_string());
    }

    gix_hash::ObjectId::from_hex(oid.as_bytes()).map_err(to_error)
}

fn resolve_commit_oid<'repo>(
    repo: &'repo gix::Repository,
    oid: &str,
) -> Result<gix::Commit<'repo>, NativeError> {
    let oid = gix_hash::ObjectId::from_hex(oid.as_bytes())
        .map_err(|error| native_error("commit_not_found", error))?;
    let object = match repo.find_object(oid) {
        Ok(object) => object,
        Err(error @ gix_object::find::existing::Error::NotFound { .. }) => {
            return Err(native_error("commit_not_found", error));
        }
        Err(error @ gix_object::find::existing::Error::Find(_)) => {
            return Err(native_error("corrupt_repository", error));
        }
    };

    object
        .try_into_commit()
        .map_err(|error| native_error("commit_not_found", error))
}

fn resolve_ref_commit<'repo>(
    repo: &'repo gix::Repository,
    rev: &str,
) -> Result<gix::Commit<'repo>, NativeError> {
    let resolved = repo
        .rev_parse_single(rev)
        .map_err(|error| native_error("ref_not_found", error))?;
    let mut object = resolved.object().map_err(|error| match error {
        error @ gix_object::find::existing::Error::NotFound { .. } => {
            native_error("corrupt_repository", error)
        }
        error @ gix_object::find::existing::Error::Find(_) => {
            native_error("corrupt_repository", error)
        }
    })?;

    loop {
        match object.kind {
            gix_object::Kind::Commit => return Ok(object.into_commit()),
            gix_object::Kind::Tag => {
                let target = object
                    .to_tag_ref_iter()
                    .target_id()
                    .map_err(|error| native_error("corrupt_repository", error))?;
                object = repo
                    .find_object(target)
                    .map_err(|error| native_error("corrupt_repository", error))?;
            }
            gix_object::Kind::Tree | gix_object::Kind::Blob => {
                return Err(native_error(
                    "ref_not_found",
                    format!("reference {rev:?} does not resolve to a commit"),
                ));
            }
        }
    }
}

fn tree_at_path<'repo>(
    root: gix::Tree<'repo>,
    relative_path: &Path,
) -> Result<gix::Tree<'repo>, NativeError> {
    if relative_path.as_os_str().is_empty() {
        return Ok(root);
    }

    let entry = root
        .lookup_entry_by_path(relative_path)
        .map_err(|error| native_error("corrupt_repository", error))?
        .ok_or_else(|| native_error("path_not_found", "path not found"))?;

    if !entry.mode().is_tree() {
        return Err(native_error(
            "path_not_found",
            "path does not point to a tree",
        ));
    }

    entry
        .object()
        .map_err(|error| native_error("corrupt_repository", error))?
        .try_into_tree()
        .map_err(|error| native_error("corrupt_repository", error))
}

fn load_diff_tree<'repo>(
    repo: &'repo gix::Repository,
    oid: gix_hash::ObjectId,
    deadline: Instant,
) -> Result<gix::Tree<'repo>, NativeError> {
    check_diff_deadline(deadline)?;
    let object = match repo.find_object(oid) {
        Ok(object) => object,
        Err(error @ gix_object::find::existing::Error::NotFound { .. }) => {
            return Err(native_error("corrupt_repository", error));
        }
        Err(gix_object::find::existing::Error::Find(error)) => {
            let kind = if error_chain_contains_storage_io(error.as_ref()) {
                "storage_unavailable"
            } else {
                "corrupt_repository"
            };
            return Err(native_error(kind, error));
        }
    };
    check_diff_deadline(deadline)?;
    object
        .try_into_tree()
        .map_err(|error| native_error("corrupt_repository", error))
}

fn validate_diff_tree(
    repo: &gix::Repository,
    root: &gix::Tree<'_>,
    deadline: Instant,
) -> Result<(), NativeError> {
    let mut pending = Vec::new();
    let mut validated = BTreeSet::new();
    validated.insert(root.id);
    validate_diff_tree_object(repo, root, &mut pending, deadline)?;

    while let Some(oid) = pending.pop() {
        check_diff_deadline(deadline)?;
        if !validated.insert(oid) {
            continue;
        }
        let tree = load_diff_tree(repo, oid, deadline)?;
        validate_diff_tree_object(repo, &tree, &mut pending, deadline)?;
    }

    check_diff_deadline(deadline)
}

fn validate_comparison_diff_tree(
    repo: &gix::Repository,
    root: &gix::Tree<'_>,
    deadline: Instant,
    budget: &mut ComparisonDiffBudget,
) -> Result<(), NativeError> {
    let mut pending = Vec::new();
    if budget.validated_trees.insert(root.id) {
        validate_comparison_diff_tree_object(repo, root, &mut pending, deadline, budget)?;
    }

    while let Some(oid) = pending.pop() {
        check_diff_deadline(deadline)?;
        if !budget.validated_trees.insert(oid) {
            continue;
        }
        let tree = load_diff_tree(repo, oid, deadline)?;
        validate_comparison_diff_tree_object(repo, &tree, &mut pending, deadline, budget)?;
    }

    check_diff_deadline(deadline)
}

fn validate_comparison_diff_tree_object(
    repo: &gix::Repository,
    tree: &gix::Tree<'_>,
    pending: &mut Vec<gix_hash::ObjectId>,
    deadline: Instant,
    budget: &mut ComparisonDiffBudget,
) -> Result<(), NativeError> {
    budget.decoded.charge(
        tree.id,
        tree.data.len(),
        "comparison diff exceeded its decoded-byte limit",
    )?;
    check_diff_deadline(deadline)?;
    let actual = gix_object::compute_hash(repo.object_hash(), gix_object::Kind::Tree, &tree.data)
        .map_err(|error| native_error("corrupt_repository", error))?;
    if actual != tree.id {
        return Err(native_error(
            "corrupt_repository",
            format_args!(
                "tree checksum mismatch: expected {}, computed {actual}",
                tree.id
            ),
        ));
    }

    let mut previous = None;
    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        check_diff_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        budget.record_tree_entry()?;
        validate_tree_entry(&mut previous, entry.filename.as_ref(), entry.mode.value())?;
        if entry.mode.is_tree() {
            pending.push(entry.oid.to_owned());
        }
    }

    check_diff_deadline(deadline)
}

fn validate_diff_tree_object(
    repo: &gix::Repository,
    tree: &gix::Tree<'_>,
    pending: &mut Vec<gix_hash::ObjectId>,
    deadline: Instant,
) -> Result<(), NativeError> {
    check_diff_deadline(deadline)?;
    let actual = gix_object::compute_hash(repo.object_hash(), gix_object::Kind::Tree, &tree.data)
        .map_err(|error| native_error("corrupt_repository", error))?;
    if actual != tree.id {
        return Err(native_error(
            "corrupt_repository",
            format_args!(
                "tree checksum mismatch: expected {}, computed {actual}",
                tree.id
            ),
        ));
    }

    let mut previous = None;
    for entry in gix_object::TreeRefIter::from_bytes(&tree.data, tree.id.kind()) {
        check_diff_deadline(deadline)?;
        let entry = entry.map_err(|error| native_error("corrupt_repository", error))?;
        validate_tree_entry(&mut previous, entry.filename.as_ref(), entry.mode.value())?;
        if entry.mode.is_tree() {
            pending.push(entry.oid.to_owned());
        }
    }

    check_diff_deadline(deadline)
}

fn process_diff_change(
    change: gix::object::tree::diff::Change<'_, '_, '_>,
    repo: &gix::Repository,
    blob_cache: &mut gix::diff::blob::Platform,
    source: &mut RetainedDiffSource,
    files: &mut Vec<NativeDiffFile>,
    changed_files: &mut u64,
    total_additions: &mut u64,
    total_deletions: &mut u64,
    deadline: Instant,
    budget: &mut Option<&mut ComparisonDiffBudget>,
) -> Result<(), NativeError> {
    check_diff_deadline(deadline)?;
    let Some(metadata) = diff_file_metadata(&change)? else {
        return Ok(());
    };

    let retention_limit = match budget.as_deref_mut() {
        Some(budget) => {
            budget.record_changed_file()?;
            budget.file_limit
        }
        None => DIFF_FILE_LIMIT,
    };

    *changed_files = changed_files
        .checked_add(1)
        .ok_or_else(|| native_error("corrupt_repository", "changed-file total overflow"))?;
    let retain_file = files.len() < retention_limit;
    if !retain_file {
        source.truncated = true;
    }

    let verified = verify_diff_resources(repo, &metadata, deadline, budget)?;
    let content_changed = metadata.old_oid != metadata.new_oid;
    let mut binary = !diff_modes_are_diffable(&metadata)
        || verified.old.is_some_and(|resource| resource.binary)
        || verified.new.is_some_and(|resource| resource.binary);
    let mut additions = 0_u64;
    let mut deletions = 0_u64;
    let mut lines = Vec::new();
    let mut file_truncated = false;

    if !content_changed {
        if retain_file {
            file_truncated |= append_diff_file_header(source, &metadata, binary, false);
        }
    } else if binary {
        if retain_file {
            file_truncated |= append_diff_file_header(source, &metadata, true, true);
        }
    } else {
        let platform = change.diff(blob_cache).map_err(diff_read_error)?;
        platform
            .resource_cache
            .options
            .skip_internal_diff_if_external_is_configured = false;
        let prepared = platform
            .resource_cache
            .prepare_diff()
            .map_err(diff_read_error)?;

        match prepared.operation {
            gix::diff::blob::platform::prepare_diff::Operation::InternalDiff { algorithm } => {
                let input = gix::diff::blob::InternedInput::new(
                    prepared.old.data.as_slice().unwrap_or_default(),
                    prepared.new.data.as_slice().unwrap_or_default(),
                );
                let diff = gix::diff::blob::diff_with_slider_heuristics(algorithm, &input);
                additions = u64::from(diff.count_additions());
                deletions = u64::from(diff.count_removals());
                check_diff_deadline(deadline)?;

                if retain_file {
                    file_truncated |= append_diff_file_header(source, &metadata, false, true);

                    if !source.truncated {
                        let consumer = StructuredDiffConsumer {
                            source,
                            lines: &mut lines,
                            file_truncated: &mut file_truncated,
                            deadline,
                            old_missing_final_newline_at: verified
                                .old
                                .and_then(|resource| resource.missing_final_newline_at),
                            new_missing_final_newline_at: verified
                                .new
                                .and_then(|resource| resource.missing_final_newline_at),
                        };
                        gix::diff::blob::UnifiedDiff::new(
                            &diff,
                            &input,
                            consumer,
                            gix::diff::blob::unified_diff::ContextSize::default(),
                        )
                        .consume()
                        .map_err(|error| {
                            if error.kind() == std::io::ErrorKind::TimedOut {
                                native_error(
                                    "scan_timeout",
                                    "commit diff exceeded the five-second deadline",
                                )
                            } else {
                                native_error("corrupt_repository", error)
                            }
                        })?;
                    } else {
                        file_truncated = true;
                    }

                    file_truncated |= !source.append_parts(&[b"\n"]);
                }
            }
            gix::diff::blob::platform::prepare_diff::Operation::SourceOrDestinationIsBinary => {
                binary = true;
                if retain_file {
                    file_truncated |= append_diff_file_header(source, &metadata, true, true);
                }
            }
            gix::diff::blob::platform::prepare_diff::Operation::ExternalCommand { .. } => {
                return Err(native_error(
                    "corrupt_repository",
                    "repository-configured external diff command was not disabled",
                ));
            }
        }
    }

    *total_additions = total_additions
        .checked_add(additions)
        .ok_or_else(|| native_error("corrupt_repository", "addition total overflow"))?;
    *total_deletions = total_deletions
        .checked_add(deletions)
        .ok_or_else(|| native_error("corrupt_repository", "deletion total overflow"))?;

    if retain_file {
        files.push((
            metadata.path,
            metadata.status.to_string(),
            metadata.old_oid.map(|oid| oid.to_string()),
            metadata.new_oid.map(|oid| oid.to_string()),
            binary,
            (
                additions,
                deletions,
                file_truncated,
                if binary { Vec::new() } else { lines },
            ),
        ));
    }

    check_diff_deadline(deadline)
}

fn diff_file_metadata(
    change: &gix::object::tree::diff::Change<'_, '_, '_>,
) -> Result<Option<DiffFileMetadata>, NativeError> {
    use gix::object::tree::diff::Change;

    let metadata = match change {
        Change::Addition {
            location,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() {
                return Ok(None);
            }
            DiffFileMetadata {
                path: location.to_vec(),
                status: "added",
                old_oid: None,
                new_oid: Some(id.detach()),
                old_mode: None,
                new_mode: Some(*entry_mode),
            }
        }
        Change::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => {
            if entry_mode.is_tree() {
                return Ok(None);
            }
            DiffFileMetadata {
                path: location.to_vec(),
                status: "deleted",
                old_oid: Some(id.detach()),
                new_oid: None,
                old_mode: Some(*entry_mode),
                new_mode: None,
            }
        }
        Change::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
        } => {
            if previous_entry_mode.is_tree() && entry_mode.is_tree() {
                return Ok(None);
            }
            DiffFileMetadata {
                path: location.to_vec(),
                status: "modified",
                old_oid: Some(previous_id.detach()),
                new_oid: Some(id.detach()),
                old_mode: Some(*previous_entry_mode),
                new_mode: Some(*entry_mode),
            }
        }
        Change::Rewrite { .. } => {
            return Err(native_error(
                "corrupt_repository",
                "rewrite detection was not disabled",
            ));
        }
    };

    Ok(Some(metadata))
}

fn verify_diff_resources(
    repo: &gix::Repository,
    metadata: &DiffFileMetadata,
    deadline: Instant,
    budget: &mut Option<&mut ComparisonDiffBudget>,
) -> Result<VerifiedDiffResources, NativeError> {
    let old = verify_diff_resource(repo, metadata.old_mode, metadata.old_oid, deadline, budget)?;
    let new = if old.is_some()
        && metadata.old_oid == metadata.new_oid
        && diff_mode_has_blob_resource(metadata.new_mode)
    {
        old
    } else {
        verify_diff_resource(repo, metadata.new_mode, metadata.new_oid, deadline, budget)?
    };

    Ok(VerifiedDiffResources { old, new })
}

fn verify_diff_resource(
    repo: &gix::Repository,
    mode: Option<gix_object::tree::EntryMode>,
    oid: Option<gix_hash::ObjectId>,
    deadline: Instant,
    budget: &mut Option<&mut ComparisonDiffBudget>,
) -> Result<Option<VerifiedDiffResource>, NativeError> {
    if !diff_mode_has_blob_resource(mode) {
        return Ok(None);
    }
    let oid = oid.ok_or_else(|| {
        native_error(
            "corrupt_repository",
            "diff blob mode is missing its object ID",
        )
    })?;

    check_diff_deadline(deadline)?;
    let object = repo.find_object(oid).map_err(diff_read_error)?;
    if let Some(budget) = budget.as_deref_mut() {
        budget.decoded.charge(
            oid,
            object.data.len(),
            "comparison diff exceeded its decoded-byte limit",
        )?;
    }
    check_diff_deadline(deadline)?;
    if object.kind != gix_object::Kind::Blob {
        return Err(native_error(
            "corrupt_repository",
            format_args!("diff entry expected blob object, found {}", object.kind),
        ));
    }

    let actual = gix_object::compute_hash(repo.object_hash(), object.kind, &object.data)
        .map_err(|error| native_error("corrupt_repository", error))?;
    if actual != oid {
        return Err(native_error(
            "corrupt_repository",
            format_args!("object checksum mismatch: expected {oid}, computed {actual}"),
        ));
    }
    check_diff_deadline(deadline)?;

    let mut binary = false;
    let mut newline_count = 0_usize;
    for byte in &object.data {
        binary |= *byte == 0;
        newline_count = newline_count
            .checked_add(usize::from(*byte == b'\n'))
            .ok_or_else(|| native_error("corrupt_repository", "diff line count overflow"))?;
    }
    let missing_final_newline = !object.data.is_empty() && !object.data.ends_with(b"\n");
    let line_count = newline_count
        .checked_add(usize::from(missing_final_newline))
        .ok_or_else(|| native_error("corrupt_repository", "diff line count overflow"))?;
    let line_count = u32::try_from(line_count)
        .map_err(|_| native_error("corrupt_repository", "diff line count exceeds u32"))?;
    check_diff_deadline(deadline)?;

    Ok(Some(VerifiedDiffResource {
        binary,
        missing_final_newline_at: missing_final_newline.then_some(line_count),
    }))
}

fn diff_mode_has_blob_resource(mode: Option<gix_object::tree::EntryMode>) -> bool {
    mode.is_some_and(|mode| {
        matches!(
            mode.kind(),
            gix_object::tree::EntryKind::Blob
                | gix_object::tree::EntryKind::BlobExecutable
                | gix_object::tree::EntryKind::Link
        )
    })
}

fn diff_modes_are_diffable(metadata: &DiffFileMetadata) -> bool {
    metadata
        .old_mode
        .into_iter()
        .chain(metadata.new_mode)
        .all(|mode| {
            matches!(
                mode.kind(),
                gix_object::tree::EntryKind::Blob
                    | gix_object::tree::EntryKind::BlobExecutable
                    | gix_object::tree::EntryKind::Link
            )
        })
}

fn append_diff_file_header(
    source: &mut RetainedDiffSource,
    metadata: &DiffFileMetadata,
    binary: bool,
    content_changed: bool,
) -> bool {
    let path = metadata.path.as_slice();
    let mut complete = source.append_parts(&[b"diff --git a/", path, b" b/", path, b"\n"]);

    match (metadata.status, metadata.old_mode, metadata.new_mode) {
        ("added", _, Some(new_mode)) => {
            complete &= append_mode_line(source, b"new file mode ", new_mode);
        }
        ("deleted", Some(old_mode), _) => {
            complete &= append_mode_line(source, b"deleted file mode ", old_mode);
        }
        ("modified", Some(old_mode), Some(new_mode)) if old_mode != new_mode => {
            complete &= append_mode_line(source, b"old mode ", old_mode);
            complete &= append_mode_line(source, b"new mode ", new_mode);
        }
        _ => {}
    }

    if !content_changed {
        return !complete;
    }

    if binary {
        complete &= append_binary_diff_line(source, metadata.status, path);
        complete &= source.append_parts(&[b"\n"]);
    } else {
        complete &= append_old_diff_header(source, metadata.status, path);
        complete &= append_new_diff_header(source, metadata.status, path);
    }

    !complete
}

fn append_mode_line(
    source: &mut RetainedDiffSource,
    prefix: &[u8],
    mode: gix_object::tree::EntryMode,
) -> bool {
    let mode = format!("{:06o}", mode.value());
    source.append_parts(&[prefix, mode.as_bytes(), b"\n"])
}

fn append_old_diff_header(source: &mut RetainedDiffSource, status: &str, path: &[u8]) -> bool {
    if status == "added" {
        source.append_parts(&[b"--- /dev/null\n"])
    } else {
        source.append_parts(&[b"--- a/", path, b"\n"])
    }
}

fn append_new_diff_header(source: &mut RetainedDiffSource, status: &str, path: &[u8]) -> bool {
    if status == "deleted" {
        source.append_parts(&[b"+++ /dev/null\n"])
    } else {
        source.append_parts(&[b"+++ b/", path, b"\n"])
    }
}

fn append_binary_diff_line(source: &mut RetainedDiffSource, status: &str, path: &[u8]) -> bool {
    match status {
        "added" => source.append_parts(&[b"Binary files /dev/null and b/", path, b" differ\n"]),
        "deleted" => source.append_parts(&[b"Binary files a/", path, b" and /dev/null differ\n"]),
        _ => source.append_parts(&[b"Binary files a/", path, b" and b/", path, b" differ\n"]),
    }
}

impl RetainedDiffSource {
    fn new(limit: usize) -> Self {
        Self {
            patch: Vec::with_capacity(limit),
            limit,
            truncated: false,
        }
    }

    fn append_parts(&mut self, parts: &[&[u8]]) -> bool {
        if self.truncated {
            return false;
        }

        let size = match parts
            .iter()
            .try_fold(0_usize, |size, part| size.checked_add(part.len()))
        {
            Some(size) => size,
            None => {
                self.truncated = true;
                return false;
            }
        };
        let remaining = self.limit.saturating_sub(self.patch.len());

        if size <= remaining {
            for part in parts {
                self.patch.extend_from_slice(part);
            }
            return true;
        }

        self.truncated = true;
        false
    }
}

struct StructuredDiffConsumer<'a> {
    source: &'a mut RetainedDiffSource,
    lines: &'a mut Vec<NativeDiffLine>,
    file_truncated: &'a mut bool,
    deadline: Instant,
    old_missing_final_newline_at: Option<u32>,
    new_missing_final_newline_at: Option<u32>,
}

impl gix::diff::blob::unified_diff::ConsumeHunk for StructuredDiffConsumer<'_> {
    type Out = ();

    fn consume_hunk(
        &mut self,
        header: gix::diff::blob::unified_diff::HunkHeader,
        lines: &[(gix::diff::blob::unified_diff::DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        self.check_deadline()?;
        let displayed_old_start = if header.before_hunk_len == 0 {
            header.before_hunk_start.saturating_sub(1)
        } else {
            header.before_hunk_start
        };
        let displayed_new_start = if header.after_hunk_len == 0 {
            header.after_hunk_start.saturating_sub(1)
        } else {
            header.after_hunk_start
        };
        let header_content = format!(
            "@@ -{},{} +{},{} @@",
            displayed_old_start, header.before_hunk_len, displayed_new_start, header.after_hunk_len
        )
        .into_bytes();
        self.append_line(
            "hunk",
            Some(displayed_old_start),
            Some(displayed_new_start),
            &header_content,
            b"",
        );

        let mut old_line = header.before_hunk_start;
        let mut new_line = header.after_hunk_start;
        for (kind, content) in lines {
            self.check_deadline()?;
            match kind {
                gix::diff::blob::unified_diff::DiffLineKind::Context => {
                    self.append_line("context", Some(old_line), Some(new_line), content, b" ");
                    old_line = old_line.saturating_add(1);
                    new_line = new_line.saturating_add(1);
                }
                gix::diff::blob::unified_diff::DiffLineKind::Add => {
                    self.append_line("added", None, Some(new_line), content, b"+");
                    new_line = new_line.saturating_add(1);
                }
                gix::diff::blob::unified_diff::DiffLineKind::Remove => {
                    self.append_line("deleted", Some(old_line), None, content, b"-");
                    old_line = old_line.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {}
}

impl StructuredDiffConsumer<'_> {
    fn append_line(
        &mut self,
        kind: &'static str,
        old_line: Option<u32>,
        new_line: Option<u32>,
        content: &[u8],
        prefix: &[u8],
    ) {
        let needs_missing_newline_marker = match kind {
            "deleted" => self
                .old_missing_final_newline_at
                .is_some_and(|line| old_line == Some(line)),
            "added" => self
                .new_missing_final_newline_at
                .is_some_and(|line| new_line == Some(line)),
            "context" => {
                self.old_missing_final_newline_at
                    .is_some_and(|line| old_line == Some(line))
                    || self
                        .new_missing_final_newline_at
                        .is_some_and(|line| new_line == Some(line))
            }
            _ => false,
        };
        let has_line_terminator = content.ends_with(b"\n");
        let retained = if needs_missing_newline_marker {
            let separator = if has_line_terminator {
                b"".as_slice()
            } else {
                b"\n".as_slice()
            };
            self.source
                .append_parts(&[prefix, content, separator, NO_FINAL_NEWLINE_MARKER])
        } else if has_line_terminator {
            self.source.append_parts(&[prefix, content])
        } else {
            self.source.append_parts(&[prefix, content, b"\n"])
        };

        if retained {
            self.lines.push((
                kind.to_string(),
                old_line,
                new_line,
                diff_line_content(content).to_vec(),
            ));
        } else {
            *self.file_truncated = true;
        }
    }

    fn check_deadline(&self) -> std::io::Result<()> {
        if Instant::now() >= self.deadline {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "commit diff exceeded the five-second deadline",
            ))
        } else {
            Ok(())
        }
    }
}

fn diff_line_content(content: &[u8]) -> &[u8] {
    let Some(without_lf) = content.strip_suffix(b"\n") else {
        return content;
    };
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

fn diff_scan_duration(deadline_ms: u64) -> Duration {
    Duration::from_millis(deadline_ms.min(DIFF_SCAN_DEADLINE.as_millis() as u64))
}

fn check_diff_deadline(deadline: Instant) -> Result<(), NativeError> {
    if Instant::now() >= deadline {
        Err(native_error(
            "scan_timeout",
            "commit diff exceeded the five-second deadline",
        ))
    } else {
        Ok(())
    }
}

fn safe_relative_path(path: &str) -> Result<PathBuf, NativeError> {
    let path = path.trim_matches('/');
    let relative_path = PathBuf::from(path);

    if relative_path.is_absolute() {
        return Err(native_error("path_not_found", "path must be relative"));
    }

    for component in relative_path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir if path.is_empty() => {}
            _ => {
                return Err(native_error(
                    "path_not_found",
                    "path contains unsafe segments",
                ));
            }
        }
    }

    Ok(relative_path)
}

fn commit_to_tuple(commit: &gix::Commit<'_>) -> Result<NativeCommit, NativeError> {
    let author = commit
        .author()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer = commit
        .committer()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let author_time = author
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let committer_time = committer
        .time()
        .map_err(|error| native_error("corrupt_repository", error))?;
    let message = commit
        .message_raw()
        .map_err(|error| native_error("corrupt_repository", error))?
        .to_string();
    let title = message.lines().next().unwrap_or_default().to_string();
    let parents = commit.parent_ids().map(|id| id.to_string()).collect();

    Ok((
        commit.id().to_string(),
        title,
        message,
        (
            author.name.to_string(),
            author.email.to_string(),
            author_time.seconds,
        ),
        (
            committer.name.to_string(),
            committer.email.to_string(),
            committer_time.seconds,
        ),
        parents,
    ))
}

fn entry_kind(kind: gix::object::tree::EntryKind) -> &'static str {
    match kind {
        gix::object::tree::EntryKind::Tree => "tree",
        gix::object::tree::EntryKind::Blob => "blob",
        gix::object::tree::EntryKind::BlobExecutable => "blob",
        gix::object::tree::EntryKind::Link => "blob",
        gix::object::tree::EntryKind::Commit => "commit",
    }
}

rustler::init!("Elixir.GitCore.Native");

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static TREE_HISTORY_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
    static MERGE_BOUNDARY_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn pull_compare_page_windows_are_bounded_and_stable() {
        assert_eq!(
            commit_range_page_window(3, 2, 2),
            CommitPageWindow {
                start: 2,
                end: 3,
                total_pages: 2,
            }
        );
        assert_eq!(
            commit_range_page_window(500, 1, usize::MAX).end,
            COMMIT_PAGE_LIMIT
        );
        assert_eq!(
            diff_page_window(3, 2, 1),
            TreePageWindow { start: 1, end: 2 }
        );
        assert_eq!(
            diff_page_window(500, 1, usize::MAX).end,
            DIFF_FILE_PAGE_LIMIT
        );
        assert_eq!(diff_scan_duration(u64::MAX), DIFF_SCAN_DEADLINE);
        assert_eq!(comparison_commit_limit(usize::MAX), COMPARISON_COMMIT_LIMIT);
        assert_eq!(
            comparison_tree_entry_limit(usize::MAX),
            COMPARISON_TREE_ENTRY_LIMIT
        );
        assert_eq!(comparison_file_limit(usize::MAX), COMPARISON_FILE_LIMIT);
        assert_eq!(comparison_byte_limit(u64::MAX), COMPARISON_BYTE_LIMIT);
    }

    #[test]
    fn pull_compare_reads_oid_range_and_diff_without_repository_mutation() {
        let fixture = MergeBoundaryFixture::new("pull-compare");
        let base = fixture.commit_with_flat_tree(0, "base");
        let first = fixture.commit_with_flat_tree_and_parent(1, "first", Some(&base));
        let head = fixture.commit_with_flat_tree_and_parent(2, "head", Some(&first));
        let before = fixture.object_and_ref_snapshot();

        let (commits, total) = commit_range_page_impl(
            fixture.path(),
            &base,
            &head,
            "1",
            50,
            COMPARISON_COMMIT_LIMIT,
            COMPARISON_BYTE_LIMIT,
            5_000,
        )
        .expect("read immutable commit range");
        assert_eq!(total, 2);
        assert_eq!(
            commits
                .into_iter()
                .map(|(commit, _)| commit.0)
                .collect::<Vec<_>>(),
            vec![head.clone(), first]
        );

        let (files, truncated, changed_files, additions, deletions) = diff_between_impl(
            fixture.path(),
            &base,
            &head,
            "1",
            100,
            DIFF_SOURCE_LIMIT,
            COMPARISON_TREE_ENTRY_LIMIT,
            COMPARISON_FILE_LIMIT,
            COMPARISON_BYTE_LIMIT,
            5_000,
        )
        .expect("read immutable aggregate diff");
        assert_eq!(
            files.into_iter().map(|file| file.0).collect::<Vec<_>>(),
            vec![b"file-00000.txt".to_vec(), b"file-00001.txt".to_vec()]
        );
        assert!(!truncated);
        assert_eq!((changed_files, additions, deletions), (2, 2, 0));
        assert_eq!(fixture.object_and_ref_snapshot(), before);
    }

    #[test]
    fn pull_compare_pages_beyond_the_legacy_diff_retention_ceiling() {
        let fixture = MergeBoundaryFixture::new("pull-compare-large-page");
        let base = fixture.commit_with_flat_tree(0, "base");
        let head = fixture.commit_with_flat_tree_and_parent(1_005, "head", Some(&base));

        let (files, truncated, changed_files, _, _) = diff_between_impl(
            fixture.path(),
            &base,
            &head,
            "11",
            100,
            1,
            COMPARISON_TREE_ENTRY_LIMIT,
            2_000,
            COMPARISON_BYTE_LIMIT,
            5_000,
        )
        .expect("read comparison page after one thousand files");

        assert_eq!(changed_files, 1_005);
        assert!(truncated);
        assert_eq!(files.len(), 5);
        assert_eq!(files.first().expect("first file").0, b"file-01000.txt");
        assert_eq!(files.last().expect("last file").0, b"file-01004.txt");
    }

    #[test]
    fn pull_merge_production_bounds_cannot_be_raised() {
        assert_eq!(merge_commit_limit(usize::MAX), MERGE_COMMIT_LIMIT);
        assert_eq!(merge_tree_entry_limit(usize::MAX), MERGE_TREE_ENTRY_LIMIT);
        assert_eq!(
            merge_changed_path_limit(usize::MAX),
            MERGE_CHANGED_PATH_LIMIT
        );
        assert_eq!(merge_byte_limit(u64::MAX), MERGE_BYTE_LIMIT);
        assert_eq!(merge_scan_duration(u64::MAX), Duration::from_secs(30));
        assert_eq!(MERGE_ANALYSIS_WORKERS, 4);
        assert_eq!(MERGE_WRITE_WORKERS, 1);
    }

    #[test]
    fn compare_and_swap_ref_accepts_only_canonical_branch_or_tag_refs() {
        assert!(validated_cas_ref_name("refs/heads/main").is_ok());
        assert!(validated_cas_ref_name("refs/tags/v1.0.0").is_ok());

        for invalid in [
            "main",
            "HEAD",
            "refs/main",
            "refs/heads/",
            "refs/heads/main.lock",
            "refs/heads/../main",
            "refs/remotes/origin/main",
        ] {
            assert!(
                matches!(validated_cas_ref_name(invalid), Err((kind, _)) if kind == "invalid_ref"),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn compare_and_swap_ref_deadline_cannot_exceed_ten_seconds() {
        assert_eq!(cas_duration(0), Duration::ZERO);
        assert_eq!(cas_duration(u64::MAX), Duration::from_secs(10));
    }

    #[test]
    fn compare_and_swap_ref_refuses_reclaim_without_stable_file_identity() {
        assert!(!stable_file_identities_match(None, None));
        assert!(stable_file_identities_match(Some((7, 11)), Some((7, 11))));
        assert!(!stable_file_identities_match(Some((7, 11)), Some((7, 12))));
    }

    #[test]
    fn compare_and_swap_ref_commits_an_exact_fast_forward_without_writing_objects() {
        let fixture = MergeBoundaryFixture::new("ref-cas");
        let commits = fixture.fast_import_empty_chain(2);
        let first = commits.get(&1).expect("first commit");
        let second = commits.get(&2).expect("second commit");
        let before_objects = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
            None,
        );

        assert_eq!(
            compare_and_swap_ref_impl(
                fixture.path().to_owned(),
                "refs/heads/cas".to_owned(),
                None,
                first.clone(),
                "fast_forward".to_owned(),
                10_000,
            ),
            Ok(first.clone())
        );
        assert_eq!(
            compare_and_swap_ref_impl(
                fixture.path().to_owned(),
                "refs/heads/cas".to_owned(),
                Some(first.clone()),
                second.clone(),
                "fast_forward".to_owned(),
                10_000,
            ),
            Ok(second.clone())
        );
        assert_eq!(
            tree_history_git(
                &["--git-dir", fixture.path(), "rev-parse", "refs/heads/cas"],
                None,
            ),
            *second
        );
        assert_eq!(
            tree_history_git(
                &[
                    "--git-dir",
                    fixture.path(),
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ],
                None,
            ),
            before_objects
        );
    }

    #[test]
    fn compare_and_swap_ref_times_out_behind_the_repository_filesystem_lock() {
        let fixture = MergeBoundaryFixture::new("ref-cas-lock");
        let commits = fixture.fast_import_empty_chain(1);
        let proposed = commits.get(&1).expect("proposed commit");
        let resource = fixture.repo_path.join("fornacast-ref-cas");
        let _held_lock = gix::lock::Marker::acquire_to_hold_resource(
            resource,
            gix::lock::acquire::Fail::Immediately,
            Some(fixture.repo_path.clone()),
        )
        .expect("hold repository CAS lock");

        assert!(matches!(
            compare_and_swap_ref_impl(
                fixture.path().to_owned(),
                "refs/heads/cas-timeout".to_owned(),
                None,
                proposed.clone(),
                "fast_forward".to_owned(),
                1,
            ),
            Err((kind, _)) if kind == "ref_timeout"
        ));
        assert!(!fixture.repo_path.join("refs/heads/cas-timeout").exists());
        assert!(fixture.repo_path.join("fornacast-ref-cas.lock").exists());
    }

    #[test]
    fn compare_and_swap_ref_recovers_a_crashed_stale_marker() {
        let fixture = MergeBoundaryFixture::new("ref-cas-crash");
        let commits = fixture.fast_import_empty_chain(1);
        let proposed = commits.get(&1).expect("proposed commit");
        let marker_path = fixture.repo_path.join("fornacast-ref-cas.lock");
        let status = Command::new(std::env::current_exe().expect("current native test executable"))
            .args([
                "--exact",
                "tests::compare_and_swap_ref_crash_holder_worker",
                "--nocapture",
            ])
            .env("FORNACAST_CAS_CRASH_HOLDER_REPO", fixture.path())
            .stdout(Stdio::null())
            .status()
            .expect("run crashing CAS lock holder");
        assert!(status.success());
        assert!(marker_path.exists());
        age_file_past_ref_deadline(&marker_path);

        assert_eq!(
            compare_and_swap_ref_impl(
                fixture.path().to_owned(),
                "refs/heads/recovered".to_owned(),
                None,
                proposed.clone(),
                "fast_forward".to_owned(),
                500,
            ),
            Ok(proposed.clone())
        );
        assert!(!marker_path.exists());
        assert!(
            std::fs::read_dir(&fixture.repo_path)
                .expect("list repository after stale reclaim")
                .all(|entry| !entry
                    .expect("repository entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with("fornacast-ref-cas.quarantine-"))
        );
    }

    #[test]
    fn compare_and_swap_ref_crash_holder_worker() {
        let Ok(repo_path) = std::env::var("FORNACAST_CAS_CRASH_HOLDER_REPO") else {
            return;
        };
        let repo_path = PathBuf::from(repo_path);
        let guard = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(repo_path.join("fornacast-ref-cas.guard"))
            .expect("crash worker opens advisory guard");
        guard.lock().expect("crash worker acquires advisory guard");
        let resource = repo_path.join("fornacast-ref-cas");
        let _marker = gix::lock::Marker::acquire_to_hold_resource(
            resource,
            gix::lock::acquire::Fail::Immediately,
            Some(repo_path),
        )
        .expect("crash worker acquires CAS marker");
        std::process::exit(0);
    }

    #[test]
    fn compare_and_swap_ref_rechecks_deadline_after_precommit_work() {
        let fixture = MergeBoundaryFixture::new("ref-cas-precommit");
        let commits = fixture.fast_import_empty_chain(1);
        let proposed = commits.get(&1).expect("proposed commit");
        let before_objects = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ],
            None,
        );

        assert!(matches!(
            compare_and_swap_ref_impl_with_precommit(
                fixture.path().to_owned(),
                "refs/heads/cas-precommit".to_owned(),
                None,
                proposed.clone(),
                "fast_forward".to_owned(),
                CAS_COMMIT_VISIT_LIMIT,
                100,
                || std::thread::sleep(Duration::from_millis(150)),
            ),
            Err((kind, _)) if kind == "ref_timeout"
        ));
        assert!(!fixture.repo_path.join("refs/heads/cas-precommit").exists());
        assert_eq!(
            tree_history_git(
                &[
                    "--git-dir",
                    fixture.path(),
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ],
                None,
            ),
            before_objects
        );
    }

    #[test]
    fn compare_and_swap_ref_ancestry_allows_50000_visits_and_rejects_50001() {
        let fixture = MergeBoundaryFixture::new("ref-cas-ancestry-limit");
        let commits = fixture.fast_import_empty_chain(50_001);
        let repo = open_physical_bare_repository(fixture.path()).expect("open ancestry fixture");
        let ancestor = parse_cas_oid(commits.get(&1).expect("first commit")).expect("ancestor");
        let at_limit =
            parse_cas_oid(commits.get(&50_000).expect("50000th commit")).expect("limit tip");
        let over_limit =
            parse_cas_oid(commits.get(&50_001).expect("50001st commit")).expect("over-limit tip");
        assert_eq!(cas_commit_limit(usize::MAX), 50_000);

        assert_eq!(
            cas_is_ancestor(
                &repo,
                ancestor,
                at_limit,
                50_000,
                Instant::now() + Duration::from_secs(10),
            ),
            Ok(true)
        );
        assert!(matches!(
            cas_is_ancestor(
                &repo,
                ancestor,
                over_limit,
                50_000,
                Instant::now() + Duration::from_secs(10),
            ),
            Err((kind, _)) if kind == "commit_limit"
        ));
    }

    #[test]
    fn compare_and_swap_ref_coordinates_concurrent_stale_reclaimers() {
        let fixture = MergeBoundaryFixture::new("ref-cas-processes");
        let commits = fixture.fast_import_empty_chain(2);
        let first = commits.get(&1).expect("first commit");
        let second = commits.get(&2).expect("second commit");
        let first_outcome = fixture.temp_path.join("cas-first.out");
        let second_outcome = fixture.temp_path.join("cas-second.out");
        let marker_path = fixture.repo_path.join("fornacast-ref-cas.lock");
        let crash_status =
            Command::new(std::env::current_exe().expect("current native test executable"))
                .args([
                    "--exact",
                    "tests::compare_and_swap_ref_crash_holder_worker",
                    "--nocapture",
                ])
                .env("FORNACAST_CAS_CRASH_HOLDER_REPO", fixture.path())
                .stdout(Stdio::null())
                .status()
                .expect("run crashing CAS lock holder");
        assert!(crash_status.success());
        age_file_past_ref_deadline(&marker_path);

        let mut first_worker = spawn_cas_process_worker(&fixture, first, &first_outcome);
        let mut second_worker = spawn_cas_process_worker(&fixture, second, &second_outcome);

        let first_status = first_worker.wait().expect("wait for first CAS process");
        let second_status = second_worker.wait().expect("wait for second CAS process");
        assert!(first_status.success());
        assert!(second_status.success());

        let outcomes = [
            std::fs::read_to_string(first_outcome).expect("read first CAS outcome"),
            std::fs::read_to_string(second_outcome).expect("read second CAS outcome"),
        ];
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| outcome.starts_with("ok:"))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| outcome.as_str() == "error:ref_exists")
                .count(),
            1
        );

        let recorded = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "rev-parse",
                "refs/heads/cas-process",
            ],
            None,
        );
        assert!(outcomes.contains(&format!("ok:{recorded}")));
        assert!(!marker_path.exists());
        assert!(
            std::fs::read_dir(&fixture.repo_path)
                .expect("list repository after concurrent reclaim")
                .all(|entry| !entry
                    .expect("repository entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with("fornacast-ref-cas.quarantine-"))
        );
    }

    #[test]
    fn compare_and_swap_ref_os_process_worker() {
        let Ok(repo_path) = std::env::var("FORNACAST_CAS_WORKER_REPO") else {
            return;
        };
        let proposed = std::env::var("FORNACAST_CAS_WORKER_PROPOSED")
            .expect("worker proposed commit environment");
        let outcome_path =
            std::env::var("FORNACAST_CAS_WORKER_OUTCOME").expect("worker outcome environment");

        let outcome = match compare_and_swap_ref_impl(
            repo_path,
            "refs/heads/cas-process".to_owned(),
            None,
            proposed,
            "fast_forward".to_owned(),
            5_000,
        ) {
            Ok(oid) => format!("ok:{oid}"),
            Err((kind, _detail)) => format!("error:{kind}"),
        };

        std::fs::write(outcome_path, outcome).expect("write CAS worker outcome");
    }

    #[test]
    fn pull_merge_validates_all_commit_bytes_before_object_work() {
        assert!(matches!(
            validated_merge_message(vec![0xff]),
            Err((kind, _)) if kind == "invalid_input"
        ));
        assert!(matches!(
            validated_merge_signature((b"bad\nname".to_vec(), b"a@b.test".to_vec(), 0, 0)),
            Err((kind, _)) if kind == "invalid_input"
        ));
        assert!(matches!(
            validated_merge_signature((b"name".to_vec(), b"a@b.test".to_vec(), 0, 1440)),
            Err((kind, _)) if kind == "invalid_input"
        ));
    }

    #[test]
    fn pull_merge_worker_returns_at_a_positive_deadline_and_discards_late_completion() {
        let finished = Arc::new(AtomicBool::new(false));
        let observed_cancellation = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let worker_observed_cancellation = Arc::clone(&observed_cancellation);
        let started = Instant::now();

        let result = run_merge_worker(
            started + Duration::from_millis(20),
            false,
            move |cancelled| {
                std::thread::sleep(Duration::from_millis(300));
                worker_observed_cancellation
                    .store(cancelled.load(Ordering::Acquire), Ordering::Release);
                worker_finished.store(true, Ordering::Release);
                Ok(17_u8)
            },
        );

        let NativeMergeWorkerResult::Deferred { error, ticket } = result else {
            panic!("a running worker must return a deferred timeout");
        };
        assert_eq!(error.0, "scan_timeout");
        assert!(started.elapsed() < Duration::from_millis(150));
        std::thread::sleep(Duration::from_millis(300));
        await_merge_worker_impl(ticket).expect("the exact timed-out worker is joinable");
        assert!(finished.load(Ordering::Acquire));
        assert!(observed_cancellation.load(Ordering::Acquire));
    }

    #[test]
    fn pull_merge_worker_ticket_holds_capacity_until_the_exact_worker_is_joined() {
        let pool = Arc::new(NativeMergeWorkerPool::new(1));
        let release = Arc::new(AtomicBool::new(false));
        let worker_release = Arc::clone(&release);

        let result = run_merge_worker_in_pool(
            Instant::now() + Duration::from_millis(20),
            Arc::clone(&pool),
            move |_| {
                while !worker_release.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            },
        );
        let NativeMergeWorkerResult::Deferred { error, ticket } = result else {
            panic!("a running worker must return a deferred timeout");
        };
        assert_eq!(error.0, "scan_timeout");
        assert_eq!(pool.in_use(), 1);

        release.store(true, Ordering::Release);
        await_merge_worker_impl(ticket).expect("join timed-out worker");
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn pull_merge_worker_slots_remain_held_until_timed_out_workers_exit() {
        let pool = Arc::new(NativeMergeWorkerPool::new(2));
        let release = Arc::new(AtomicBool::new(false));
        let mut tickets = Vec::new();

        for _ in 0..2 {
            let worker_release = Arc::clone(&release);
            let result = run_merge_worker_in_pool(
                Instant::now() + Duration::from_millis(20),
                Arc::clone(&pool),
                move |_| {
                    while !worker_release.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Ok(())
                },
            );
            let NativeMergeWorkerResult::Deferred { error, ticket } = result else {
                panic!("running workers must return deferred timeouts");
            };
            assert_eq!(error.0, "scan_timeout");
            tickets.push(ticket);
        }
        assert_eq!(pool.in_use(), 2);

        let unexpectedly_started = Arc::new(AtomicBool::new(false));
        let worker_started = Arc::clone(&unexpectedly_started);
        let result = run_merge_worker_in_pool(
            Instant::now() + Duration::from_millis(20),
            Arc::clone(&pool),
            move |_| {
                worker_started.store(true, Ordering::Release);
                Ok(())
            },
        );
        assert!(matches!(
            result,
            NativeMergeWorkerResult::Complete(Err((kind, _))) if kind == "scan_timeout"
        ));
        assert!(!unexpectedly_started.load(Ordering::Acquire));
        assert_eq!(pool.in_use(), 2);

        release.store(true, Ordering::Release);
        for ticket in tickets {
            await_merge_worker_impl(ticket).expect("join released merge worker");
        }
        assert_eq!(pool.in_use(), 0);

        let NativeMergeWorkerResult::Complete(Ok(completed)) = run_merge_worker_in_pool(
            Instant::now() + Duration::from_secs(1),
            Arc::clone(&pool),
            |_| Ok(17_u8),
        ) else {
            panic!("released native worker capacity is reusable");
        };
        assert_eq!(completed.value, 17);
        drop(completed);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn pull_merge_rejects_a_blob_over_the_production_byte_limit_without_writes() {
        let fixture = MergeBoundaryFixture::new("blob-bytes");
        let commit = fixture.commit_with_single_blob(8 * 1024 * 1024 + 1);
        let before = fixture.object_and_ref_snapshot();

        let result = bounded_merge(
            fixture.path(),
            &commit,
            &commit,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            Some(test_merge_commit()),
        );
        assert!(matches!(result, Err((kind, _)) if kind == "merge_byte_limit"));
        assert_eq!(fixture.object_and_ref_snapshot(), before);
    }

    #[test]
    fn pull_merge_does_not_recharge_one_eight_mib_blob_referenced_twice() {
        let fixture = MergeBoundaryFixture::new("unique-blob-bytes");
        let commit = fixture.commit_with_repeated_blob(MERGE_BLOB_LIMIT as usize, 2);

        bounded_merge(
            fixture.path(),
            &commit,
            &commit,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        )
        .expect("one unique eight-MiB blob remains within the aggregate byte limit");
    }

    #[test]
    fn pull_merge_generated_tree_reuses_the_exact_one_file_object_budget() {
        let fixture = MergeBoundaryFixture::new("generated-tree-reuse");
        let commit = fixture.commit_with_flat_tree(1, "one file");
        let tree_oid = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "rev-parse",
                &format!("{commit}^{{tree}}"),
            ],
            None,
        );
        let commit_oid = gix_hash::ObjectId::from_hex(commit.as_bytes()).expect("commit oid");
        let tree_oid = gix_hash::ObjectId::from_hex(tree_oid.as_bytes()).expect("tree oid");
        let blob_oid = gix_hash::ObjectId::from_hex(fixture.blob_oid.as_bytes()).expect("blob oid");
        let mut repo = open_physical_bare_repository(fixture.path())
            .expect("open merge fixture")
            .with_object_memory();
        let exact_unique_bytes = [commit_oid, tree_oid, blob_oid]
            .into_iter()
            .map(|oid| {
                repo.find_header(oid).expect("object header").size() + MERGE_OBJECT_ENTRY_OVERHEAD
            })
            .sum();
        // Exercise the writer directly: a full merge simultaneously retains three path maps, and
        // that legitimate path headroom is larger than this duplicate tree's temporary encoding.
        let byte_budget = MergeByteBudget::new(exact_unique_bytes);
        for oid in [commit_oid, tree_oid, blob_oid] {
            charge_merge_object(&repo, oid, &byte_budget).expect("charge unique input object");
        }
        let tree_data = repo
            .find_object(tree_oid)
            .expect("tree object")
            .data
            .clone();
        let tree =
            gix_object::TreeRef::from_bytes(&tree_data, repo.object_hash()).expect("one-file tree");
        let objects = BudgetedMergeObjects {
            repo: &repo,
            budget: &byte_budget,
        };

        assert_eq!(
            gix_object::Write::write(&objects, &tree)
                .expect("an identical generated tree must reuse its existing charge"),
            tree_oid
        );
        assert!(
            take_merge_object_memory(&mut repo)
                .expect("read merge object memory")
                .is_empty(),
            "the already-present tree must not be inserted into merge object memory"
        );
    }

    #[test]
    fn pull_merge_rejects_retained_long_paths_before_the_tree_entry_limit() {
        let fixture = MergeBoundaryFixture::new("retained-path-bytes");
        let commit = fixture.commit_with_long_prefix_tree(25_000, 3_900);
        let before = fixture.object_and_ref_snapshot();

        let result = bounded_merge(
            fixture.path(),
            &commit,
            &commit,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            Some(test_merge_commit()),
        );
        assert!(matches!(result, Err((kind, _)) if kind == "merge_byte_limit"));
        assert_eq!(fixture.object_and_ref_snapshot(), before);
    }

    #[test]
    fn pull_merge_charges_generated_objects_before_in_memory_insertion() {
        let fixture = MergeBoundaryFixture::new("generated-bytes");
        let mut repo = open_physical_bare_repository(fixture.path())
            .expect("open merge fixture")
            .with_object_memory();
        let byte_budget = MergeByteBudget::new(4);
        let objects = BudgetedMergeObjects {
            repo: &repo,
            budget: &byte_budget,
        };

        let result = gix_object::Write::write_buf(&objects, gix_object::Kind::Blob, b"four");
        assert!(matches!(
            result,
            Err(error) if error_chain_contains_merge_byte_limit(error.as_ref())
        ));

        assert!(
            take_merge_object_memory(&mut repo)
                .expect("read merge object memory")
                .is_empty()
        );
    }

    #[test]
    fn pull_merge_enforces_the_exact_50000_commit_boundary() {
        let fixture = MergeBoundaryFixture::new("commits");
        let marks = fixture.fast_import_empty_chain(MERGE_COMMIT_LIMIT + 1);

        let (analysis, merge_oid) = bounded_merge(
            fixture.path(),
            &marks[&1],
            &marks[&MERGE_COMMIT_LIMIT],
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        )
        .expect("the exact production commit budget is accepted");
        assert_eq!(analysis.3, (MERGE_COMMIT_LIMIT - 1) as u64);
        assert_eq!(analysis.5, (MERGE_COMMIT_LIMIT - 1) as u64);
        assert!(merge_oid.is_none());

        let before = fixture.object_and_ref_snapshot();
        let result = bounded_merge(
            fixture.path(),
            &marks[&1],
            &marks[&(MERGE_COMMIT_LIMIT + 1)],
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        );
        assert!(matches!(result, Err((kind, _)) if kind == "commit_limit"));
        assert_eq!(fixture.object_and_ref_snapshot(), before);

        MERGE_WORKERS_STARTED.store(0, Ordering::Release);
        let before = fixture.object_and_ref_snapshot();
        let result = bounded_merge(
            fixture.path(),
            &marks[&1],
            &marks[&MERGE_COMMIT_LIMIT],
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            100,
            Some(test_merge_commit()),
        );
        assert!(matches!(result, Err((kind, _)) if kind == "scan_timeout"));
        let workers_started = MERGE_WORKERS_STARTED.load(Ordering::Acquire);
        assert!(
            workers_started > 0,
            "the positive deadline must expire after the computation worker starts"
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(fixture.object_and_ref_snapshot(), before);
    }

    #[test]
    fn pull_merge_enforces_the_exact_100000_tree_entry_boundary() {
        let fixture = MergeBoundaryFixture::new("tree-entries");
        let exact = fixture.commit_with_flat_tree(MERGE_TREE_ENTRY_LIMIT / 4, "exact tree");
        let over = fixture.commit_with_flat_tree(MERGE_TREE_ENTRY_LIMIT / 4 + 1, "over tree");

        bounded_merge(
            fixture.path(),
            &exact,
            &exact,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        )
        .expect("the exact aggregate tree-entry budget is accepted");

        let before = fixture.object_and_ref_snapshot();
        let result = bounded_merge(
            fixture.path(),
            &over,
            &over,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        );
        assert!(matches!(result, Err((kind, _)) if kind == "tree_entry_limit"));
        assert_eq!(fixture.object_and_ref_snapshot(), before);
    }

    #[test]
    fn pull_merge_enforces_the_exact_10000_changed_path_boundary() {
        let fixture = MergeBoundaryFixture::new("changed-paths");
        let root = fixture.commit_with_flat_tree(0, "root");
        let base = fixture.commit_with_flat_tree_and_parent(1, "base", Some(&root));
        let exact = fixture.commit_with_flat_tree_and_parent(
            MERGE_CHANGED_PATH_LIMIT,
            "exact changed paths",
            Some(&root),
        );
        let over = fixture.commit_with_flat_tree_and_parent(
            MERGE_CHANGED_PATH_LIMIT + 1,
            "over changed paths",
            Some(&root),
        );

        let (analysis, _) = bounded_merge(
            fixture.path(),
            &base,
            &exact,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        )
        .expect("the exact changed-path budget is accepted");
        assert_eq!(analysis.6, MERGE_CHANGED_PATH_LIMIT as u64);

        let before = fixture.object_and_ref_snapshot();
        let result = bounded_merge(
            fixture.path(),
            &base,
            &over,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            u64::MAX,
            u64::MAX,
            None,
        );
        assert!(matches!(result, Err((kind, _)) if kind == "changed_path_limit"));
        assert_eq!(fixture.object_and_ref_snapshot(), before);
    }

    #[test]
    fn search_reasons_have_one_fixed_serialization_order() {
        let stops = SearchStopFlags {
            file_limit: true,
            byte_limit: true,
            deadline: true,
            result_limit: true,
        };

        assert_eq!(
            ordered_search_reasons(&stops),
            ["file_limit", "byte_limit", "deadline", "result_limit"]
        );
    }

    #[test]
    fn lfs_object_expansion_is_replay_safe_and_pages_tree_children() {
        let fixture = MergeBoundaryFixture::new("lfs-object-expansion");
        let commit = fixture.commit_with_flat_tree(2, "two paths to one candidate");
        let tree = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "rev-parse",
                &format!("{commit}^{{tree}}"),
            ],
            None,
        );

        let first = expand_lfs_scan_object_impl(fixture.path(), &tree, "tree", 0, 1)
            .expect("first bounded tree page");
        let replay = expand_lfs_scan_object_impl(fixture.path(), &tree, "tree", 0, 1)
            .expect("replayed first tree page");
        assert_eq!(first, replay, "the same offset must replay exactly");
        assert_eq!(first.0, "tree");
        assert_eq!(first.1.len(), 1);
        let next_offset = first.3.expect("a second tree page");

        let second = expand_lfs_scan_object_impl(fixture.path(), &tree, "tree", next_offset, 1)
            .expect("second bounded tree page");
        assert_eq!(second.1.len(), 1);
        assert_eq!(second.3, None);
        assert_eq!(
            first.1[0], second.1[0],
            "the caller deduplicates queue OIDs"
        );

        let blob = expand_lfs_scan_object_impl(fixture.path(), &first.1[0].0, "blob", 0, 1)
            .expect("small complete blob candidate");
        assert_eq!(blob.0, "blob");
        assert_eq!(blob.1, Vec::<NativeLfsChild>::new());
        assert_eq!(blob.2, Some((b"merge boundary\n".to_vec(), 15)));
        assert_eq!(blob.3, None);
    }

    #[test]
    fn lfs_object_expansion_pages_commit_history_and_peels_annotated_tags() {
        let fixture = MergeBoundaryFixture::new("lfs-history-expansion");
        let root = fixture.commit_with_flat_tree(1, "root");
        let head = fixture.commit_with_flat_tree_and_parent(1, "head", Some(&root));

        let first = expand_lfs_scan_object_impl(fixture.path(), &head, "commit", 0, 1)
            .expect("commit tree page");
        assert_eq!(first.0, "commit");
        assert_eq!(first.1.len(), 1);
        assert_eq!(first.1[0].1, "tree");
        let second = expand_lfs_scan_object_impl(
            fixture.path(),
            &head,
            "commit",
            first.3.expect("commit parent page"),
            1,
        )
        .expect("commit parent page");
        assert_eq!(second.1, vec![(root.clone(), "commit".to_string())]);
        assert_eq!(second.3, None);

        let tag_body = format!(
            "object {head}\ntype commit\ntag v1\ntagger Test <test@example.com> 1 +0000\n\nrelease\n"
        );
        let tag = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "hash-object",
                "-t",
                "tag",
                "-w",
                "--stdin",
            ],
            Some(tag_body.as_bytes()),
        );
        let outer_tag_body = format!(
            "object {tag}\ntype tag\ntag stable\ntagger Test <test@example.com> 2 +0000\n\nstable\n"
        );
        let outer_tag = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "hash-object",
                "-t",
                "tag",
                "-w",
                "--stdin",
            ],
            Some(outer_tag_body.as_bytes()),
        );
        let outer = expand_lfs_scan_object_impl(fixture.path(), &outer_tag, "tag_or_commit", 0, 1)
            .expect("outer annotated tag expansion");
        assert_eq!(outer.1, vec![(tag.clone(), "tag".to_string())]);

        let expanded = expand_lfs_scan_object_impl(fixture.path(), &tag, "tag_or_commit", 0, 1)
            .expect("annotated tag expansion");
        assert_eq!(expanded.0, "tag");
        assert_eq!(expanded.1, vec![(head, "commit".to_string())]);
        assert_eq!(expanded.3, None);
    }

    #[test]
    fn lfs_object_expansion_never_materializes_large_blob_candidates() {
        let fixture = MergeBoundaryFixture::new("lfs-large-blob-expansion");
        let commit = fixture.commit_with_single_blob(1_025);
        let tree = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "rev-parse",
                &format!("{commit}^{{tree}}"),
            ],
            None,
        );
        let expanded_tree = expand_lfs_scan_object_impl(fixture.path(), &tree, "tree", 0, 1)
            .expect("large blob tree expansion");
        let blob_oid = &expanded_tree.1[0].0;
        let expanded_blob = expand_lfs_scan_object_impl(fixture.path(), blob_oid, "blob", 0, 1)
            .expect("large blob metadata expansion");
        assert_eq!(expanded_blob.0, "blob");
        assert_eq!(expanded_blob.2, None);
    }

    #[test]
    fn lfs_tree_expansion_rejects_noncanonical_order_and_nonboundary_offsets() {
        let fixture = MergeBoundaryFixture::new("lfs-invalid-tree-expansion");
        let blob = gix_hash::ObjectId::from_hex(fixture.blob_oid.as_bytes()).expect("blob oid");
        let mut invalid_tree = Vec::new();
        for name in [b"z".as_slice(), b"a".as_slice()] {
            invalid_tree.extend_from_slice(b"100644 ");
            invalid_tree.extend_from_slice(name);
            invalid_tree.push(0);
            invalid_tree.extend_from_slice(blob.as_slice());
        }
        let invalid_tree_oid = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "hash-object",
                "--literally",
                "-t",
                "tree",
                "-w",
                "--stdin",
            ],
            Some(&invalid_tree),
        );

        let result = expand_lfs_scan_object_impl(fixture.path(), &invalid_tree_oid, "tree", 0, 10);
        assert!(matches!(result, Err((kind, _)) if kind == "corrupt_repository"));

        let valid_commit = fixture.commit_with_flat_tree(1, "valid tree");
        let valid_tree = tree_history_git(
            &[
                "--git-dir",
                fixture.path(),
                "rev-parse",
                &format!("{valid_commit}^{{tree}}"),
            ],
            None,
        );
        let result = expand_lfs_scan_object_impl(fixture.path(), &valid_tree, "tree", 1, 1);
        assert!(matches!(result, Err((kind, _)) if kind == "invalid_input"));
    }

    #[test]
    fn lfs_object_expansion_supports_sha256_repositories() {
        let sequence = TREE_HISTORY_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path = std::env::temp_dir().join(format!(
            "fornacast-lfs-sha256-{}-{sequence}",
            std::process::id()
        ));
        let repo_path = temp_path.join("repo.git");
        let _ = std::fs::remove_dir_all(&temp_path);
        std::fs::create_dir_all(&temp_path).expect("create SHA-256 LFS fixture");
        let repo = tree_history_path(&repo_path);
        tree_history_git(&["init", "--bare", "--object-format=sha256", repo], None);
        let blob = tree_history_git(
            &["--git-dir", repo, "hash-object", "-w", "--stdin"],
            Some(b"sha256 pointer candidate\n"),
        );
        let tree = tree_history_git(
            &["--git-dir", repo, "mktree"],
            Some(format!("100644 blob {blob}\tasset.lfs\n").as_bytes()),
        );

        let expansion =
            expand_lfs_scan_object_impl(repo, &tree, "tree", 0, 1).expect("SHA-256 tree expansion");
        assert_eq!(expansion.1, vec![(blob.clone(), "blob".to_string())]);
        let candidate =
            expand_lfs_scan_object_impl(repo, &blob, "blob", 0, 1).expect("SHA-256 blob expansion");
        assert_eq!(
            candidate.2,
            Some((b"sha256 pointer candidate\n".to_vec(), 25))
        );

        let _ = std::fs::remove_dir_all(temp_path);
    }

    #[test]
    fn search_deadline_override_cannot_raise_the_two_second_ceiling() {
        assert_eq!(search_scan_duration(0), Duration::ZERO);
        assert_eq!(search_scan_duration(1_250), Duration::from_millis(1_250));
        assert_eq!(search_scan_duration(u64::MAX), SEARCH_SCAN_DEADLINE);
    }

    #[test]
    fn search_byte_override_cannot_raise_the_sixty_four_mib_ceiling() {
        assert_eq!(search_byte_limit(0), 0);
        assert_eq!(search_byte_limit(SEARCH_BYTE_LIMIT), 67_108_864);
        assert_eq!(search_byte_limit(SEARCH_BYTE_LIMIT + 1), 67_108_864);
        assert_eq!(search_byte_limit(u64::MAX), 67_108_864);
    }

    #[test]
    fn analysis_overrides_preserve_zero_and_cannot_raise_production_maxima() {
        assert_eq!(analysis_file_limit(0), 0);
        assert_eq!(analysis_file_limit(17), 17);
        assert_eq!(analysis_file_limit(u64::MAX), ANALYSIS_FILE_LIMIT);
        assert_eq!(analysis_byte_limit(0), 0);
        assert_eq!(analysis_byte_limit(17), 17);
        assert_eq!(analysis_byte_limit(u64::MAX), ANALYSIS_BYTE_LIMIT);
        assert_eq!(analysis_scan_duration(0), Duration::ZERO);
        assert_eq!(analysis_scan_duration(1_250), Duration::from_millis(1_250));
        assert_eq!(analysis_scan_duration(u64::MAX), ANALYSIS_SCAN_DEADLINE);
    }

    #[test]
    fn analysis_started_stop_counts_only_the_visited_prefix_and_skips_finalization() {
        let fixture = AnalysisStopFixture::new();
        let repo = gix::open(&fixture.repo_path).expect("open analysis-stop fixture");
        let stop_after_first_chunk: Rc<RefCell<dyn FnMut(u64) -> bool>> =
            Rc::new(RefCell::new(|active_bytes| active_bytes != 0));

        let (languages, total_bytes, files_scanned, bytes_scanned, truncated) =
            repository_analysis_from_tree(
                &repo,
                fixture.tree_oid,
                ANALYSIS_FILE_LIMIT,
                ANALYSIS_BYTE_LIMIT,
                stop_after_first_chunk,
            )
            .expect("an incomplete false-oid visit must remain partial success");

        assert!(languages.is_empty());
        assert_eq!(total_bytes, 0);
        assert_eq!(files_scanned, 1);
        assert!(bytes_scanned > 0);
        assert!(bytes_scanned < fixture.body_size);
        assert!(truncated);

        let never_stop: Rc<RefCell<dyn FnMut(u64) -> bool>> = Rc::new(RefCell::new(|_| false));
        let error = repository_analysis_from_tree(
            &repo,
            fixture.tree_oid,
            ANALYSIS_FILE_LIMIT,
            ANALYSIS_BYTE_LIMIT,
            never_stop,
        )
        .expect_err("a complete visit must finalize the false physical oid");
        assert_eq!(error.0, "corrupt_repository");
        assert!(error.1.contains("checksum mismatch"));
    }

    #[test]
    fn disk_usage_deadline_override_cannot_raise_the_two_second_ceiling() {
        assert_eq!(disk_usage_scan_duration(0), Duration::ZERO);
        assert_eq!(
            disk_usage_scan_duration(1_250),
            Duration::from_millis(1_250)
        );
        assert_eq!(disk_usage_scan_duration(u64::MAX), DISK_USAGE_SCAN_DEADLINE);
    }

    #[test]
    fn streaming_utf8_validation_handles_chunk_boundaries_and_rejects_false_sequences() {
        let mut valid = Utf8Validator::new();
        valid.push(&[0xf0, 0x9f]);
        valid.push(&[0x98, 0x80]);
        assert!(valid.complete());

        for bytes in [
            &[0xc0, 0x80][..],
            &[0xe0, 0x80, 0x80][..],
            &[0xed, 0xa0, 0x80][..],
            &[0xf4, 0x90, 0x80, 0x80][..],
            &[0xf0, 0x9f, 0x98][..],
        ] {
            let mut invalid = Utf8Validator::new();
            invalid.push(bytes);
            assert!(!invalid.complete(), "{bytes:?} must be invalid UTF-8");
        }
    }

    struct TreeHistoryFixture {
        temp_path: PathBuf,
        repo_path: PathBuf,
        tip_oid: String,
    }

    struct MergeBoundaryFixture {
        temp_path: PathBuf,
        repo_path: PathBuf,
        blob_oid: String,
    }

    fn spawn_cas_process_worker(
        fixture: &MergeBoundaryFixture,
        proposed: &str,
        outcome_path: &Path,
    ) -> std::process::Child {
        Command::new(std::env::current_exe().expect("current native test executable"))
            .args([
                "--exact",
                "tests::compare_and_swap_ref_os_process_worker",
                "--nocapture",
            ])
            .env("FORNACAST_CAS_WORKER_REPO", fixture.path())
            .env("FORNACAST_CAS_WORKER_PROPOSED", proposed)
            .env("FORNACAST_CAS_WORKER_OUTCOME", outcome_path)
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn CAS process worker")
    }

    fn age_file_past_ref_deadline(path: &Path) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open stale CAS marker");
        let modified = std::time::SystemTime::now()
            .checked_sub(REF_UPDATE_DEADLINE + Duration::from_secs(1))
            .expect("stale marker timestamp");
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .expect("age CAS marker");
    }

    fn test_merge_commit() -> PreparedMergeCommit {
        PreparedMergeCommit {
            author: validated_merge_signature((
                b"Boundary Author".to_vec(),
                b"author@example.com".to_vec(),
                1_700_000_000,
                0,
            ))
            .expect("valid boundary author"),
            committer: validated_merge_signature((
                b"Boundary Committer".to_vec(),
                b"committer@example.com".to_vec(),
                1_700_000_001,
                0,
            ))
            .expect("valid boundary committer"),
            message: "Boundary merge".into(),
        }
    }

    impl MergeBoundaryFixture {
        fn new(name: &str) -> Self {
            let sequence = MERGE_BOUNDARY_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let temp_path = std::env::temp_dir().join(format!(
                "fornacast-merge-boundary-{name}-{}-{sequence}",
                std::process::id()
            ));
            let repo_path = temp_path.join("repo.git");
            let _ = std::fs::remove_dir_all(&temp_path);
            std::fs::create_dir_all(&temp_path).expect("create merge-boundary fixture");
            tree_history_git(
                &[
                    "init",
                    "--bare",
                    "--object-format=sha1",
                    tree_history_path(&repo_path),
                ],
                None,
            );
            let blob_oid = tree_history_git(
                &[
                    "--git-dir",
                    tree_history_path(&repo_path),
                    "hash-object",
                    "-w",
                    "--stdin",
                ],
                Some(b"merge boundary\n"),
            );
            Self {
                temp_path,
                repo_path,
                blob_oid,
            }
        }

        fn path(&self) -> &str {
            tree_history_path(&self.repo_path)
        }

        fn fast_import_empty_chain(&self, count: usize) -> BTreeMap<usize, String> {
            let marks_path = self.temp_path.join("marks");
            let mut input = Vec::with_capacity(count.saturating_mul(180));
            for mark in 1..=count {
                use std::fmt::Write as _;

                let mut command = String::new();
                write!(
                    command,
                    "commit refs/heads/chain\nmark :{mark}\nauthor Boundary <boundary@example.com> {mark} +0000\ncommitter Boundary <boundary@example.com> {mark} +0000\ndata 1\nx\n"
                )
                .expect("format fast-import commit");
                if mark == 1 {
                    command.push_str("deleteall\n");
                } else {
                    writeln!(command, "from :{}", mark - 1).expect("format fast-import parent");
                }
                command.push('\n');
                input.extend_from_slice(command.as_bytes());
            }
            let export_marks = format!("--export-marks={}", tree_history_path(&marks_path));
            tree_history_git(
                &[
                    "--git-dir",
                    self.path(),
                    "fast-import",
                    "--quiet",
                    &export_marks,
                ],
                Some(&input),
            );

            std::fs::read_to_string(marks_path)
                .expect("read fast-import marks")
                .lines()
                .map(|line| {
                    let (mark, oid) = line.split_once(' ').expect("valid fast-import mark");
                    (
                        mark.trim_start_matches(':')
                            .parse::<usize>()
                            .expect("numeric fast-import mark"),
                        oid.to_owned(),
                    )
                })
                .collect()
        }

        fn commit_with_flat_tree(&self, entries: usize, message: &str) -> String {
            self.commit_with_flat_tree_and_parent(entries, message, None)
        }

        fn commit_with_single_blob(&self, size: usize) -> String {
            let body = vec![b'x'; size];
            let blob_oid = tree_history_git(
                &["--git-dir", self.path(), "hash-object", "-w", "--stdin"],
                Some(&body),
            );
            let tree = format!("100644 blob {blob_oid}\tlarge.bin\n");
            let tree_oid =
                tree_history_git(&["--git-dir", self.path(), "mktree"], Some(tree.as_bytes()));
            tree_history_git(
                &[
                    "--git-dir",
                    self.path(),
                    "commit-tree",
                    &tree_oid,
                    "-m",
                    "large blob",
                ],
                None,
            )
        }

        fn commit_with_repeated_blob(&self, size: usize, entries: usize) -> String {
            let body = vec![b'x'; size];
            let blob_oid = tree_history_git(
                &["--git-dir", self.path(), "hash-object", "-w", "--stdin"],
                Some(&body),
            );
            let tree = (0..entries)
                .map(|index| format!("100644 blob {blob_oid}\tlarge-{index}.bin\n"))
                .collect::<String>();
            let tree_oid =
                tree_history_git(&["--git-dir", self.path(), "mktree"], Some(tree.as_bytes()));
            tree_history_git(
                &[
                    "--git-dir",
                    self.path(),
                    "commit-tree",
                    &tree_oid,
                    "-m",
                    "repeated large blob",
                ],
                None,
            )
        }

        fn commit_with_long_prefix_tree(&self, entries: usize, prefix_len: usize) -> String {
            let mut inner_tree = String::with_capacity(entries.saturating_mul(80));
            for index in 0..entries {
                use std::fmt::Write as _;

                writeln!(
                    inner_tree,
                    "100644 blob {}\tfile-{index:05}.txt",
                    self.blob_oid
                )
                .expect("format long-prefix tree entry");
            }
            let inner_oid = tree_history_git(
                &["--git-dir", self.path(), "mktree"],
                Some(inner_tree.as_bytes()),
            );
            let prefix = "p".repeat(prefix_len);
            let root_tree = format!("040000 tree {inner_oid}\t{prefix}\n");
            let root_oid = tree_history_git(
                &["--git-dir", self.path(), "mktree"],
                Some(root_tree.as_bytes()),
            );
            tree_history_git(
                &[
                    "--git-dir",
                    self.path(),
                    "commit-tree",
                    &root_oid,
                    "-m",
                    "long retained paths",
                ],
                None,
            )
        }

        fn commit_with_flat_tree_and_parent(
            &self,
            entries: usize,
            message: &str,
            parent: Option<&str>,
        ) -> String {
            let mut tree = String::with_capacity(entries.saturating_mul(80));
            for index in 0..entries {
                use std::fmt::Write as _;

                writeln!(tree, "100644 blob {}\tfile-{index:05}.txt", self.blob_oid)
                    .expect("format merge-boundary tree");
            }
            let tree_oid =
                tree_history_git(&["--git-dir", self.path(), "mktree"], Some(tree.as_bytes()));
            let mut args = vec!["--git-dir", self.path(), "commit-tree", &tree_oid];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            args.extend(["-m", message]);
            tree_history_git(&args, None)
        }

        fn object_and_ref_snapshot(&self) -> (String, String) {
            (
                tree_history_git(
                    &[
                        "--git-dir",
                        self.path(),
                        "cat-file",
                        "--batch-all-objects",
                        "--batch-check=%(objectname)",
                    ],
                    None,
                ),
                tree_history_git(
                    &[
                        "--git-dir",
                        self.path(),
                        "for-each-ref",
                        "--format=%(refname) %(objectname)",
                    ],
                    None,
                ),
            )
        }
    }

    impl Drop for MergeBoundaryFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.temp_path);
        }
    }

    struct AnalysisStopFixture {
        temp_path: PathBuf,
        repo_path: PathBuf,
        tree_oid: gix_hash::ObjectId,
        body_size: u64,
    }

    impl AnalysisStopFixture {
        fn new() -> Self {
            let sequence = TREE_HISTORY_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let temp_path = std::env::temp_dir().join(format!(
                "fornacast-analysis-stop-{}-{sequence}",
                std::process::id()
            ));
            let repo_path = temp_path.join("repo.git");
            let _ = std::fs::remove_dir_all(&temp_path);
            std::fs::create_dir_all(&temp_path).expect("create analysis-stop fixture");
            tree_history_git(
                &[
                    "init",
                    "--bare",
                    "--object-format=sha1",
                    tree_history_path(&repo_path),
                ],
                None,
            );

            let body = vec![b'x'; 3 * 1024 * 1024 + 257];
            let real_oid = tree_history_git(
                &[
                    "--git-dir",
                    tree_history_path(&repo_path),
                    "hash-object",
                    "-w",
                    "--stdin",
                ],
                Some(&body),
            );
            let false_oid = "1111111111111111111111111111111111111111";
            let objects = repo_path.join("objects");
            let real_path = objects.join(&real_oid[..2]).join(&real_oid[2..]);
            let false_path = objects.join(&false_oid[..2]).join(&false_oid[2..]);
            std::fs::create_dir_all(false_path.parent().expect("false object parent"))
                .expect("create false object parent");
            std::fs::copy(real_path, false_path).expect("alias blob under false oid");

            let tree_oid = tree_history_git(
                &["--git-dir", tree_history_path(&repo_path), "mktree"],
                Some(format!("100644 blob {false_oid}\tsource.rs\n").as_bytes()),
            );

            Self {
                temp_path,
                repo_path,
                tree_oid: gix_hash::ObjectId::from_hex(tree_oid.as_bytes())
                    .expect("parse analysis tree oid"),
                body_size: body.len() as u64,
            }
        }
    }

    impl Drop for AnalysisStopFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.temp_path);
        }
    }

    impl TreeHistoryFixture {
        fn new() -> Self {
            let sequence = TREE_HISTORY_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
            let temp_path = std::env::temp_dir().join(format!(
                "fornacast-tree-history-{}-{sequence}",
                std::process::id()
            ));
            let repo_path = temp_path.join("repo.git");
            let _ = std::fs::remove_dir_all(&temp_path);
            std::fs::create_dir_all(&temp_path).expect("create tree-history fixture");
            tree_history_git(
                &[
                    "init",
                    "--bare",
                    "--object-format=sha1",
                    tree_history_path(&repo_path),
                ],
                None,
            );
            let blob_oid = tree_history_git(
                &[
                    "--git-dir",
                    tree_history_path(&repo_path),
                    "hash-object",
                    "-w",
                    "--stdin",
                ],
                Some(b"tree history\n"),
            );
            let tree_input = (0..205)
                .map(|index| format!("100644 blob {blob_oid}\tfile-{index:03}.txt\n"))
                .collect::<String>();
            let tree_oid = tree_history_git(
                &["--git-dir", tree_history_path(&repo_path), "mktree"],
                Some(tree_input.as_bytes()),
            );
            let tip_oid = tree_history_git(
                &[
                    "--git-dir",
                    tree_history_path(&repo_path),
                    "commit-tree",
                    &tree_oid,
                    "-m",
                    "tree history root",
                ],
                None,
            );
            Self {
                temp_path,
                repo_path,
                tip_oid,
            }
        }
    }

    impl Drop for TreeHistoryFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.temp_path);
        }
    }

    #[test]
    fn empty_commit_graph_has_one_valid_empty_page() {
        assert_eq!(
            commit_page_window(0, 1, COMMIT_PAGE_LIMIT),
            CommitPageWindow {
                start: 0,
                end: 0,
                total_pages: 1,
            }
        );
    }

    #[test]
    fn huge_commit_page_saturates_to_an_empty_window() {
        assert_eq!(
            commit_page_window(58, usize::MAX, COMMIT_PAGE_LIMIT),
            CommitPageWindow {
                start: 58,
                end: 58,
                total_pages: 2,
            }
        );
    }

    #[test]
    fn commit_deadline_override_cannot_raise_the_production_ceiling() {
        assert_eq!(commit_scan_duration(60_000), COMMIT_SCAN_DEADLINE);
        assert_eq!(commit_scan_duration(17), Duration::from_millis(17));
    }

    #[test]
    fn every_tree_page_runs_exactly_one_graph_walk_for_zero_one_or_two_hundred_rows() {
        let fixture = TreeHistoryFixture::new();

        for (page, per_page, expected_rows) in [("3", 200, 0), ("1", 1, 1), ("1", 200, 200)] {
            TREE_HISTORY_GRAPH_WALKS.store(0, Ordering::Relaxed);
            let (rows, total) = read_tree_with_history_impl(
                tree_history_path(&fixture.repo_path).to_string(),
                fixture.tip_oid.clone(),
                Vec::new(),
                page.to_string(),
                per_page,
                5_000,
            )
            .expect("read bounded tree history");

            assert_eq!(total, 205);
            assert_eq!(rows.len(), expected_rows);
            assert_eq!(TREE_HISTORY_GRAPH_WALKS.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn loose_object_error_only_treats_filesystem_io_as_storage_unavailable() {
        let open_error = gix::odb::loose::find::Error::Io {
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            action: "open or map",
            path: PathBuf::from("objects/00/object"),
        };
        assert!(error_chain_contains_storage_io(&open_error));

        let empty_file_error = gix::odb::loose::find::Error::Io {
            source: std::io::Error::other("empty loose object file"),
            action: "open or map",
            path: PathBuf::from("objects/00/object"),
        };
        assert!(!error_chain_contains_storage_io(&empty_file_error));

        let inflate_error = gix::odb::loose::find::Error::Io {
            source: std::io::Error::from(std::io::ErrorKind::InvalidInput),
            action: "inflate",
            path: PathBuf::from("objects/00/object"),
        };
        assert!(!error_chain_contains_storage_io(&inflate_error));
    }

    #[test]
    fn object_error_only_treats_terminal_os_io_as_storage_unavailable() {
        let inaccessible_index =
            gix::odb::store::load_index::Error::Inaccessible(PathBuf::from("objects/pack"));
        assert!(error_chain_contains_storage_io(&inaccessible_index));

        let structural_index = gix::odb::store::load_index::Error::InsufficientSlots {
            current: 1,
            needed: 1,
        };
        assert!(!error_chain_contains_storage_io(&structural_index));

        let terminal_os_error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(error_chain_contains_storage_io(&terminal_os_error));

        let wrapped_structural_error = std::io::Error::other(std::fmt::Error);
        assert!(!error_chain_contains_storage_io(&wrapped_structural_error));
    }

    fn tree_history_path(path: &Path) -> &str {
        path.to_str().expect("UTF-8 tree-history fixture path")
    }

    fn tree_history_git(args: &[&str], input: Option<&[u8]>) -> String {
        let mut command = Command::new("git");
        command
            .args(args)
            .env("GIT_AUTHOR_NAME", "Fornacast Tree Test")
            .env("GIT_AUTHOR_EMAIL", "tree@example.com")
            .env("GIT_COMMITTER_NAME", "Fornacast Tree Test")
            .env("GIT_COMMITTER_EMAIL", "tree@example.com")
            .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if input.is_some() {
            command.stdin(Stdio::piped());
        }

        let mut child = command.spawn().expect("spawn tree-history git fixture");
        if let Some(input) = input {
            child
                .stdin
                .take()
                .expect("tree-history git stdin")
                .write_all(input)
                .expect("write tree-history git fixture");
        }
        let output = child.wait_with_output().expect("wait for git fixture");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("UTF-8 git fixture output")
            .trim()
            .to_string()
    }
}
