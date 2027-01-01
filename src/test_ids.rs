//! The tests a quality gate ran, read from the test runner's machine-readable
//! report (ADD-652), for the gate result the worker reports on the ticket.
//!
//! The only report the worker reads is cargo-nextest's JUnit XML, which
//! nextest writes under `<target-dir>/nextest/<profile>/` when the
//! repository's `.config/nextest.toml` gives the profile a `junit` path
//! (`cargo llvm-cov nextest` writes it under `target/llvm-cov-target/`).
//! RustGrid's backend repository already enables this; the worker does not
//! turn it on for other repositories. Without a report, test IDs are omitted.
//!
//! A report is an unverified runner statement, not independent proof that
//! a test executed. The worker snapshots candidates immediately before each
//! command attempt and reads only new/changed reports with times inside that
//! attempt. Unchanged earlier/agent-planted reports are excluded. This does
//! not prove a report written by repository-controlled code is truthful.
//! When a report cannot be read, is not JUnit, or names a test outside RustGrid's bounds, the gate lists no tests at all:
//! never part of a list, never a guess. The list is the run's own statement;
//! RustGrid stores it unverified.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The most identifiers one check may list (RustGrid's `MAX_CHECK_TEST_IDS`).
pub const MAX_TEST_IDS: usize = 2_000;
/// The longest identifier RustGrid takes, in characters (`MAX_TEST_ID_CHARS`).
pub const MAX_TEST_ID_CHARS: usize = 300;
/// The most identifier text one report carries, so a list within the count
/// bound cannot push the gate report past the API's body limit.
const MAX_TEST_ID_BYTES: usize = 256 * 1024;
/// Maximum total JUnit bytes read for one attempt, not per file.
const MAX_REPORT_BYTES: u64 = 32 * 1024 * 1024;
/// Bound both directory scans and parser storage for untrusted reports.
const MAX_SCAN_ENTRIES: usize = 4096;
const MAX_CANDIDATES: usize = 128;
const MAX_DISTINCT_IDS: usize = 100_000;
const MAX_XML_DEPTH: usize = 128;
const MAX_ATTRIBUTES: usize = 64;
/// The most JUnit files one gate's tests are read from.
const MAX_REPORTS: usize = 16;
/// How far a file's time may be from the gate's start or end and still count.
const CLOCK_SLACK: std::time::Duration = std::time::Duration::from_secs(1);
/// How deep below `nextest/<profile>/` a `junit` path may put its file.
const MAX_REPORT_DEPTH: usize = 3;

/// The tests a gate says it ran, in the shape RustGrid takes them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReportedTests {
    /// Every test the gate ran, at most [`MAX_TEST_IDS`], sorted.
    Listed(Vec<String>),
    /// The gate ran this many tests, more than [`MAX_TEST_IDS`], so it lists
    /// none: "not listed" is then never read as "none ran".
    Counted(usize),
}

/// A stored snapshot of file metadata. Identity is compared before/after
/// opening so an agent-controlled path substitution is never read as the
/// discovered report. On Unix we also refuse multi-link regular files.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Stamp {
    modified: SystemTime,
    length: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

fn stamp(metadata: &fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(Stamp {
        modified: metadata.modified().ok()?,
        length: metadata.len(),
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

/// The JUnit files present immediately before one command attempt. A failed
/// or oversized initial scan means we cannot establish freshness; omit.
#[derive(Debug, Default)]
pub struct ReportSnapshot {
    files: Option<BTreeMap<PathBuf, Stamp>>,
    // Open the checkout itself before running the command, and never read
    // data by resolving an arbitrary pathname after that command runs.
    root: Option<fs::File>,
}

impl ReportSnapshot {
    pub fn take(root: &Path) -> Self {
        let handle = open_root(root);
        let files = handle.as_ref().and_then(|_| {
            candidate_reports(root)?
                .into_iter()
                .map(|path| {
                    let metadata = fs::symlink_metadata(root.join(&path)).ok()?;
                    Some((path, stamp(&metadata)?))
                })
                .collect()
        });
        Self {
            files,
            root: handle,
        }
    }

    pub fn tests_since(
        &self,
        root: &Path,
        started: SystemTime,
        finished: SystemTime,
    ) -> Option<ReportedTests> {
        let files = self.files.as_ref()?;
        let handle = self.root.as_ref()?;
        let started = started.checked_sub(CLOCK_SLACK).unwrap_or(started);
        let finished = finished.checked_add(CLOCK_SLACK)?;
        let mut written = Vec::new();
        let mut total_bytes = 0u64;
        for path in candidate_reports(root)? {
            let metadata = fs::symlink_metadata(root.join(&path)).ok()?;
            let state = stamp(&metadata)?;
            if files.get(&path) == Some(&state) {
                continue;
            }
            if state.modified < started || state.modified > finished {
                continue;
            }
            if !metadata.is_file() || !single_link(&metadata) {
                return None;
            }
            total_bytes = total_bytes.checked_add(state.length)?;
            if total_bytes > MAX_REPORT_BYTES || written.len() >= MAX_REPORTS {
                return None;
            }
            written.push((path, state));
        }
        if written.is_empty() {
            return None;
        }
        let mut ids = BTreeSet::new();
        for (path, expected) in written {
            let mut file = open_report(handle, &path)?;
            let before = file.metadata().ok()?;
            if !before.is_file() || !single_link(&before) || stamp(&before)? != expected {
                return None;
            }
            let mut text = String::new();
            // Even a concurrent append cannot exceed the validated length.
            (&mut file)
                .take(expected.length.checked_add(1)?)
                .read_to_string(&mut text)
                .ok()?;
            let after = file.metadata().ok()?;
            if text.len() as u64 != expected.length
                || !single_link(&after)
                || stamp(&after)? != expected
            {
                return None;
            }
            ids.extend(junit_test_ids(&text)?);
            if ids.len() > MAX_DISTINCT_IDS {
                return None;
            }
        }
        bounded(ids)
    }
}

/// Open only a regular, single-link file below an already-open checkout.
/// Every component is opened relative to its parent fd with O_NOFOLLOW;
/// symlink_metadata followed by path-based read would be a TOCTOU boundary.
#[cfg(unix)]
fn open_root(root: &Path) -> Option<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
        .ok()
}

#[cfg(unix)]
fn open_report(root: &fs::File, relative: &Path) -> Option<fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let mut parent = root.try_clone().ok()?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        let name = CString::new(name.as_bytes()).ok()?;
        let directory = components.peek().is_some();
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK
            | if directory { libc::O_DIRECTORY } else { 0 };
        // SAFETY: parent is an open fd; CString is NUL-terminated; no create
        // flag is set; a successful fd is immediately owned and closed by RAII.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        // SAFETY: openat returned a new fd not owned by another Rust object.
        parent = fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    Some(parent)
}

#[cfg(unix)]
fn single_link(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink() == 1
}

// A platform without this anchored no-follow reader reports no test names,
// rather than weakening the checkout boundary. The command still runs.
#[cfg(not(unix))]
fn open_root(_root: &Path) -> Option<fs::File> {
    None
}
#[cfg(not(unix))]
fn open_report(_root: &fs::File, _relative: &Path) -> Option<fs::File> {
    None
}
#[cfg(not(unix))]
fn single_link(_metadata: &fs::Metadata) -> bool {
    false
}

/// IDs are kept as given, with no truncation or invented substitutions;
/// reject any detected credential-shaped ID rather than transmit it.
fn valid_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id.chars().count() <= MAX_TEST_ID_CHARS
        && !id.chars().any(char::is_control)
        && crate::trace::redact::redact(id) == id
        && crate::error::redact_diagnostic(id.to_owned()) == id
}

fn bounded(ids: BTreeSet<String>) -> Option<ReportedTests> {
    if ids.is_empty() || !ids.iter().all(|id| valid_id(id)) {
        return None;
    }
    if ids.len() > MAX_TEST_IDS {
        return Some(ReportedTests::Counted(ids.len()));
    }
    let ids: Vec<_> = ids.into_iter().collect();
    // Bound serialized text, including JSON escaping, rather than raw bytes.
    (serde_json::to_vec(&ids).ok()?.len() <= MAX_TEST_ID_BYTES)
        .then_some(ReportedTests::Listed(ids))
}

/// The nextest XML candidates. Refuse an incomplete walk (entry or depth
/// bounds) rather than report a partial list. Paths are relative to the
/// checkout; content reads later use the anchored directory fd.
fn candidate_reports(root: &Path) -> Option<Vec<PathBuf>> {
    let target = root.join("target");
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    }
    // llvm-cov's conventional target alias is itself a supported report
    // location; a symlink there can hide a whole second nextest tree.
    if fs::symlink_metadata(target.join("llvm-cov-target"))
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return None;
    }
    let mut budget = MAX_SCAN_ENTRIES;
    let mut nextest_dirs = vec![target.join("nextest")];
    nextest_dirs.extend(
        real_dirs(&target, &mut budget, false)?
            .into_iter()
            .map(|dir| dir.join("nextest")),
    );
    let mut reports = Vec::new();
    for nextest in nextest_dirs {
        for profile in real_dirs(&nextest, &mut budget, true)? {
            collect_xml(&profile, MAX_REPORT_DEPTH, &mut reports, &mut budget)?;
        }
    }
    let mut relative = reports
        .into_iter()
        .map(|p| Some(p.strip_prefix(root).ok()?.to_path_buf()))
        .collect::<Option<Vec<_>>>()?;
    relative.sort();
    relative.dedup();
    Some(relative)
}

fn entries(dir: &Path, budget: &mut usize) -> Option<Vec<fs::DirEntry>> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Some(Vec::new()), // symlink directories are not followed
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    }
    let mut listed = Vec::new();
    for item in fs::read_dir(dir).ok()? {
        *budget = budget.checked_sub(1)?;
        listed.push(item.ok()?);
    }
    Some(listed)
}

fn real_dirs(dir: &Path, budget: &mut usize, nextest: bool) -> Option<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    if nextest && fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return None;
    }
    for entry in entries(dir, budget)? {
        let kind = entry.file_type().ok()?;
        if nextest && kind.is_symlink() {
            // A linked profile could hide another report; no partial list.
            return None;
        }
        if kind.is_dir() {
            dirs.push(entry.path());
        }
    }
    Some(dirs)
}

fn collect_xml(dir: &Path, depth: usize, out: &mut Vec<PathBuf>, budget: &mut usize) -> Option<()> {
    for entry in entries(dir, budget)? {
        let kind = entry.file_type().ok()?;
        let path = entry.path();
        if kind.is_symlink() {
            // A linked name may be a file or directory; either can hide
            // additional reports. Omit the entire list, not just this path.
            return None;
        }
        if kind.is_dir() {
            if depth <= 1 {
                // We cannot know whether the unseen subtree contains reports.
                return None;
            }
            collect_xml(&path, depth - 1, out, budget)?;
        } else if path.extension().is_some_and(|ext| ext == "xml") {
            if !kind.is_file() || out.len() >= MAX_CANDIDATES {
                return None;
            }
            out.push(path);
        }
    }
    Some(())
}

/// The identifiers of the tests a JUnit report says ran, each
/// `<classname> <name>` (nextest's `<binary-id> <test-name>`), or the name
/// alone without a class. A test marked `<skipped>` did not run. `None` when
/// the text is not a well-formed JUnit report.
pub fn junit_test_ids(text: &str) -> Option<BTreeSet<String>> {
    let mut parser = Parser {
        rest: text.strip_prefix('\u{feff}').unwrap_or(text),
    };
    let mut stack: Vec<String> = Vec::new();
    let mut ids = BTreeSet::new();
    let mut case: Option<(String, bool)> = None;
    let mut root_seen = false;
    while let Some(token) = parser.next()? {
        match token {
            Token::Open {
                name,
                attributes,
                closed,
            } => {
                if stack.is_empty() {
                    if root_seen || !matches!(name.as_str(), "testsuites" | "testsuite") {
                        return None;
                    }
                    root_seen = true;
                }
                if matches!(name.as_str(), "testsuite" | "testsuites")
                    && stack.last().is_some_and(|parent| {
                        !matches!(parent.as_str(), "testsuite" | "testsuites")
                    })
                {
                    return None;
                }
                if name == "testcase" {
                    if case.is_some() || stack.last().is_none_or(|parent| parent != "testsuite") {
                        return None;
                    }
                    let id = test_id(&attributes)?;
                    if !valid_id(&id) || ids.len() >= MAX_DISTINCT_IDS {
                        return None;
                    }
                    if closed {
                        ids.insert(id);
                    } else {
                        case = Some((id, false));
                    }
                } else if name == "skipped"
                    && stack.last().is_some_and(|parent| parent == "testcase")
                    && let Some((_, skipped)) = case.as_mut()
                {
                    *skipped = true;
                }
                if !closed {
                    if stack.len() >= MAX_XML_DEPTH {
                        return None;
                    }
                    stack.push(name);
                }
            }
            Token::Close(name) => {
                if stack.pop()? != name {
                    return None;
                }
                if name == "testcase"
                    && let Some((id, skipped)) = case.take()
                    && !skipped
                {
                    ids.insert(id);
                }
            }
            Token::Text(text) => {
                if stack.is_empty() && !text.trim().is_empty() {
                    return None;
                }
            }
        }
    }
    (root_seen && stack.is_empty()).then_some(ids)
}

fn test_id(attributes: &[(String, String)]) -> Option<String> {
    let get = |key: &str| {
        attributes
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let name = get("name").filter(|name| !name.trim().is_empty())?;
    Some(match get("classname").filter(|class| !class.is_empty()) {
        Some(class) if class.trim().is_empty() => return None,
        Some(class) => format!("{class} {name}"),
        None => name.to_owned(),
    })
}

enum Token {
    Open {
        name: String,
        attributes: Vec<(String, String)>,
        closed: bool,
    },
    Close(String),
    Text(String),
}

/// Just enough XML for a JUnit report: elements, attributes, text, comments,
/// CDATA, the declaration and processing instructions. A document type
/// declaration, an entity other than the five predefined ones and a
/// character reference, or anything malformed is refused, so nothing is
/// expanded and nothing is guessed.
struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    /// The next token, `Ok(None)` at the end, `None` (outer) when malformed.
    /// Comments, the declaration and processing instructions are skipped.
    fn next(&mut self) -> Option<Option<Token>> {
        loop {
            if self.rest.is_empty() {
                return Some(None);
            }
            if !self.rest.starts_with('<') {
                let end = self.rest.find('<').unwrap_or(self.rest.len());
                let text = decode(&self.rest[..end])?;
                self.rest = &self.rest[end..];
                return Some(Some(Token::Text(text)));
            }
            if let Some(rest) = self.rest.strip_prefix("<!--") {
                let end = rest.find("-->")?;
                self.rest = &rest[end + 3..];
                continue;
            }
            if let Some(rest) = self.rest.strip_prefix("<![CDATA[") {
                let end = rest.find("]]>")?;
                let text = rest[..end].to_owned();
                self.rest = &rest[end + 3..];
                return Some(Some(Token::Text(text)));
            }
            if let Some(rest) = self.rest.strip_prefix("<?") {
                let end = rest.find("?>")?;
                self.rest = &rest[end + 2..];
                continue;
            }
            if self.rest.starts_with("<!") {
                return None;
            }
            if let Some(rest) = self.rest.strip_prefix("</") {
                let end = rest.find('>')?;
                let name = rest[..end].trim();
                if !is_name(name) {
                    return None;
                }
                let name = name.to_owned();
                self.rest = &rest[end + 1..];
                return Some(Some(Token::Close(name)));
            }
            return self.open_tag().map(Some);
        }
    }

    fn open_tag(&mut self) -> Option<Token> {
        let mut rest = &self.rest[1..];
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        if !is_name(name) {
            return None;
        }
        let name = name.to_owned();
        rest = &rest[name_end..];
        let mut attributes = Vec::new();
        loop {
            let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
            let separated = trimmed.len() != rest.len();
            rest = trimmed;
            if let Some(after) = rest.strip_prefix("/>") {
                self.rest = after;
                return Some(Token::Open {
                    name,
                    attributes,
                    closed: true,
                });
            }
            if let Some(after) = rest.strip_prefix('>') {
                self.rest = after;
                return Some(Token::Open {
                    name,
                    attributes,
                    closed: false,
                });
            }
            // XML attributes need a separator, including after a quoted
            // preceding value. A close token itself needs no whitespace.
            if !separated {
                return None;
            }
            let equals = rest.find('=')?;
            let key = rest[..equals].trim();
            if attributes.len() >= MAX_ATTRIBUTES
                || !is_name(key)
                || attributes.iter().any(|(seen, _)| seen == key)
            {
                return None;
            }
            rest = rest[equals + 1..].trim_start();
            let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            rest = &rest[1..];
            let end = rest.find(quote)?;
            let raw = &rest[..end];
            if raw.contains('<') {
                return None;
            }
            attributes.push((key.to_owned(), decode(raw)?));
            rest = &rest[end + 1..];
        }
    }
}

fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_' || first == ':')
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '-' | '.'))
}

/// `text` with its entity and character references replaced, or `None` for
/// an unknown or malformed one, or a character XML does not allow.
fn decode(text: &str) -> Option<String> {
    if !text.chars().all(xml_char) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find(';')?;
        let reference = &after[..end];
        let decoded = match reference {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = reference.strip_prefix('#')?;
                let code = match number.strip_prefix('x') {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => number.parse().ok()?,
                };
                char::from_u32(code).filter(|c| xml_char(*c))?
            }
        };
        out.push(decoded);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r') || !c.is_control()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Duration;

    const NEXTEST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="4" failures="1" errors="0" uuid="d0c0">
    <testsuite name="ticket-core" tests="2" disabled="0" errors="0" failures="0">
        <testcase name="models::agents::tests::bounds" classname="ticket-core" timestamp="2026-12-21T10:00:00Z" time="0.001">
        </testcase>
        <testcase name="tests::quoted_&quot;name&quot;_&amp;_more" classname="ticket-core" time="0.001"/>
    </testsuite>
    <testsuite name="ticket-cmd::it" tests="2" disabled="0" errors="0" failures="1">
        <testcase name="evidence_it::lists_tests" classname="ticket-cmd::it" time="1.2">
            <failure type="test failure"><![CDATA[assertion `left == right` failed <tag>]]></failure>
            <system-out>a &lt; b</system-out>
        </testcase>
        <testcase name="evidence_it::ignored" classname="ticket-cmd::it" time="0">
            <skipped/>
        </testcase>
    </testsuite>
</testsuites>
"#;

    #[test]
    fn nextest_junit_lists_every_test_that_ran_and_no_skipped_one() {
        let ids: Vec<_> = junit_test_ids(NEXTEST).unwrap().into_iter().collect();
        assert_eq!(
            ids,
            [
                "ticket-cmd::it evidence_it::lists_tests",
                "ticket-core models::agents::tests::bounds",
                "ticket-core tests::quoted_\"name\"_&_more",
            ]
        );
    }

    /// A report cargo-nextest 0.9.120 wrote for a crate with a passing, a
    /// failing, an ignored and a nested unit test and an integration test.
    #[test]
    fn a_real_nextest_report_names_the_tests_that_ran() {
        let text = include_str!("../tests/fixtures/nextest-0.9.120-junit.xml");
        let ids: Vec<_> = junit_test_ids(text).unwrap().into_iter().collect();
        assert_eq!(
            ids,
            [
                "nxdemo tests::fails",
                "nxdemo tests::inner::nested",
                "nxdemo tests::passes",
                "nxdemo::it integration",
            ]
        );
    }

    #[test]
    fn a_report_that_is_not_well_formed_junit_lists_nothing() {
        for text in [
            "",
            "not xml",
            "<html><testcase name=\"a\"/></html>",
            "<testsuites><testcase name=\"a\"></testsuites>",
            "<testsuites><testcase name=\"a\"/>",
            "<testsuites><testcase classname=\"c\"/></testsuites>",
            "<testsuites><testcase name=\"a&unknown;\"/></testsuites>",
            "<testsuites><testcase name=\"a&#0;\"/></testsuites>",
            "<!DOCTYPE x [<!ENTITY e \"boom\">]><testsuites><testcase name=\"&e;\"/></testsuites>",
            "<testsuites><testcase name=\"a\" name=\"b\"/></testsuites>",
            "<testsuites><testcase name=\"a\"><testcase name=\"b\"/></testcase></testsuites>",
            "<testsuites/><testsuites/>",
            "<testsuites/>trailing",
            "<testsuites><testcase name=\"a\"/></testsuites",
        ] {
            assert_eq!(junit_test_ids(text), None, "{text}");
        }
        for text in [
            "<testsuite><testcase name='a'classname='b'/></testsuite>",
            "<testsuite><system-out><testsuite><testcase name='spoof'/></testsuite></system-out></testsuite>",
            "<testsuites><extension><testsuite><testcase name='spoof'/></testsuite></extension></testsuites>",
            "<testsuites><testcase name='direct'/></testsuites>",
        ] {
            assert_eq!(junit_test_ids(text), None, "{text}");
        }
        // A single suite as the root is JUnit too.
        assert_eq!(
            junit_test_ids("<testsuite><!-- c --><testcase name='a'/></testsuite>")
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["a"]
        );
    }

    #[test]
    fn identifiers_are_sent_within_rustgrid_bounds_or_not_at_all() {
        let set = |ids: Vec<String>| ids.into_iter().collect::<BTreeSet<_>>();
        assert_eq!(bounded(BTreeSet::new()), None);
        let most: Vec<String> = (0..MAX_TEST_IDS).map(|i| format!("t{i:05}")).collect();
        assert_eq!(
            bounded(set(most.clone())),
            Some(ReportedTests::Listed(most))
        );
        let over: Vec<String> = (0..=MAX_TEST_IDS).map(|i| format!("t{i:05}")).collect();
        assert_eq!(
            bounded(set(over)),
            Some(ReportedTests::Counted(MAX_TEST_IDS + 1))
        );
        let longest = "x".repeat(MAX_TEST_ID_CHARS);
        assert_eq!(
            bounded(set(vec![longest.clone()])),
            Some(ReportedTests::Listed(vec![longest]))
        );
        // One identifier RustGrid would refuse drops the whole list rather
        // than leaving a partial one.
        let too_long = "x".repeat(MAX_TEST_ID_CHARS + 1);
        assert_eq!(bounded(set(vec!["a".into(), too_long])), None);
        assert_eq!(bounded(set(vec!["a".into(), " ".into()])), None);
        assert_eq!(bounded(set(vec!["a".into(), "b\u{1b}[31m".into()])), None);
        // Count-only evidence must validate every reported name, too.
        let mut too_many: Vec<String> =
            (0..=MAX_TEST_IDS).map(|i| format!("valid{i:05}")).collect();
        too_many.push("x".repeat(MAX_TEST_ID_CHARS + 1));
        assert_eq!(bounded(set(too_many)), None);
        let synthetic_credential_shaped = ["password=", "fixture-only"].concat();
        assert_eq!(
            bounded(set(vec!["a".into(), synthetic_credential_shaped])),
            None
        );
        let heavy: Vec<String> = (0..1_000).map(|i| format!("{i:0>290}")).collect();
        assert_eq!(bounded(set(heavy)), None);
    }

    #[cfg(unix)]
    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[cfg(unix)]
    fn set_modified(path: &Path, at: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    #[cfg(unix)]
    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rustgrid-agent-test-ids-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[cfg(unix)]
    #[test]
    fn only_reports_the_gate_wrote_while_it_ran_count() {
        let root = scratch("fresh");
        let planted = root.join("target/nextest/ci/junit.xml");
        write(&planted, NEXTEST);
        // A report left in the workspace before the gate, even one dated in
        // the future, is not the gate's.
        let future = SystemTime::now() + Duration::from_secs(3_600);
        set_modified(&planted, future);
        let snapshot = ReportSnapshot::take(&root);
        let started = SystemTime::now();
        let finished = future + Duration::from_secs(60);
        assert_eq!(snapshot.tests_since(&root, started, finished), None);

        // One the gate writes, here under llvm-cov's target, counts.
        let written = root.join("target/llvm-cov-target/nextest/ci/junit.xml");
        write(
            &written,
            "<testsuites><testsuite name='s'><testcase classname='c' name='t'/></testsuite></testsuites>",
        );
        let now = SystemTime::now() + Duration::from_secs(1);
        assert_eq!(
            snapshot.tests_since(&root, started, now),
            Some(ReportedTests::Listed(vec!["c t".into()]))
        );
        // Not when it was written outside the gate's window.
        set_modified(&written, started - Duration::from_secs(10));
        assert_eq!(snapshot.tests_since(&root, started, now), None);
        set_modified(&written, now + Duration::from_secs(10));
        assert_eq!(snapshot.tests_since(&root, started, now), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_report_the_gate_wrote_lists_nothing() {
        let root = scratch("unreadable");
        let snapshot = ReportSnapshot::take(&root);
        let started = SystemTime::now() - Duration::from_secs(1);
        write(
            &root.join("target/nextest/default/junit.xml"),
            "<testsuite><testcase name='a'/></testsuite>",
        );
        write(&root.join("target/nextest/default/other.xml"), "<truncated");
        let finished = SystemTime::now() + Duration::from_secs(1);
        assert_eq!(snapshot.tests_since(&root, started, finished), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn no_report_lists_nothing() {
        let root = scratch("none");
        let snapshot = ReportSnapshot::take(&root);
        let started = SystemTime::now() - Duration::from_secs(1);
        write(&root.join("target/debug/junit.xml"), NEXTEST);
        write(&root.join("junit.xml"), NEXTEST);
        let finished = SystemTime::now() + Duration::from_secs(1);
        assert_eq!(snapshot.tests_since(&root, started, finished), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_report_is_not_followed() {
        let root = scratch("link");
        let outside = root.join("outside.xml");
        write(&outside, NEXTEST);
        let snapshot = ReportSnapshot::take(&root);
        let started = SystemTime::now() - Duration::from_secs(1);
        let link = root.join("target/nextest/ci/junit.xml");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let finished = SystemTime::now() + Duration::from_secs(1);
        assert_eq!(snapshot.tests_since(&root, started, finished), None);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(all(test, unix))]
mod boundary_tests {
    use super::*;
    use std::{os::unix::fs::symlink, time::Duration};

    #[test]
    fn links_cannot_cross_the_open_checkout_boundary() {
        let checkout = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let relative = Path::new("target/nextest/ci/junit.xml");
        let report = outside.path().join("fixture.xml");
        fs::write(&report, "<testsuite><testcase name='fixture'/></testsuite>").unwrap();
        let parent = checkout
            .path()
            .join(relative)
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&parent).unwrap();
        let snapshot = ReportSnapshot::take(checkout.path());
        let before = SystemTime::now() - Duration::from_secs(1);
        fs::hard_link(&report, checkout.path().join(relative)).unwrap();
        assert!(
            snapshot
                .tests_since(checkout.path(), before, SystemTime::now())
                .is_none()
        );
        fs::remove_file(checkout.path().join(relative)).unwrap();
        fs::remove_dir(&parent).unwrap();
        symlink(outside.path(), &parent).unwrap();
        let handle = snapshot.root.as_ref().unwrap();
        assert!(open_report(handle, &relative.with_file_name("fixture.xml")).is_none());
    }

    #[test]
    fn shallow_valid_report_and_ambiguous_subtree_omit_entire_list() {
        for variant in ["deep", "symlink", "fifo", "llvm-cov-alias"] {
            let checkout = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let snapshot = ReportSnapshot::take(checkout.path());
            let before = SystemTime::now() - Duration::from_secs(1);
            let folder = checkout.path().join("target/nextest/ci");
            fs::create_dir_all(&folder).unwrap();
            let xml = "<testsuite><testcase name='fixture'/></testsuite>";
            fs::write(folder.join("shallow.xml"), xml).unwrap();
            match variant {
                "deep" => {
                    let deep = folder.join("a/b/c/d");
                    fs::create_dir_all(&deep).unwrap();
                    fs::write(deep.join("other.xml"), xml).unwrap();
                }
                "symlink" => {
                    fs::write(outside.path().join("other.xml"), xml).unwrap();
                    symlink(outside.path(), folder.join("other-profile")).unwrap();
                }
                "llvm-cov-alias" => {
                    let nested = outside.path().join("nextest/ci");
                    fs::create_dir_all(&nested).unwrap();
                    fs::write(nested.join("other.xml"), xml).unwrap();
                    symlink(
                        outside.path(),
                        checkout.path().join("target/llvm-cov-target"),
                    )
                    .unwrap();
                }
                "fifo" => {
                    use std::ffi::CString;
                    use std::os::unix::ffi::OsStrExt;
                    let name =
                        CString::new(folder.join("other.xml").as_os_str().as_bytes()).unwrap();
                    // SAFETY: NUL-terminated scratch-only pathname, mode owner only.
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                }
                _ => unreachable!(),
            }
            assert!(
                snapshot
                    .tests_since(checkout.path(), before, SystemTime::now())
                    .is_none(),
                "{variant} must not report only shallow IDs"
            );
        }
    }

    #[test]
    fn incomplete_snapshot_cannot_report_a_partial_list() {
        let checkout = tempfile::tempdir().unwrap();
        let folder = checkout.path().join("target/nextest/ci");
        fs::create_dir_all(&folder).unwrap();
        for index in 0..=MAX_CANDIDATES {
            fs::write(folder.join(format!("{index}.xml")), "<testsuite/>").unwrap();
        }
        let snapshot = ReportSnapshot::take(checkout.path());
        assert!(snapshot.files.is_none());
        let before = SystemTime::now() - Duration::from_secs(1);
        assert!(
            snapshot
                .tests_since(checkout.path(), before, SystemTime::now())
                .is_none()
        );
    }
}
