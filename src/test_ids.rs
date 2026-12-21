//! The tests a quality gate ran, read from the test runner's machine-readable
//! report (ADD-652), for the gate result the worker reports on the ticket.
//!
//! The only report the worker reads is cargo-nextest's JUnit XML, which
//! nextest writes under `<target-dir>/nextest/<profile>/` when the
//! repository's `.config/nextest.toml` gives the profile a `junit` path
//! (`cargo llvm-cov nextest` writes it under `target/llvm-cov-target/`). The
//! worker does not turn it on: a repository without it reports no tests.
//!
//! A report counts only when the gate wrote it: the worker lists the
//! candidate files before the gate runs, and takes a file only if it is new
//! or changed since and was last written while the gate ran. A report the
//! agent left in the workspace, or one from an earlier gate, is not this
//! gate's. When a report the gate wrote cannot be read, is not JUnit, or
//! names a test outside RustGrid's bounds, the gate lists no tests at all:
//! never part of a list, never a guess. The list is the run's own statement;
//! RustGrid stores it unverified.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The most identifiers one check may list (RustGrid's `MAX_CHECK_TEST_IDS`).
pub const MAX_TEST_IDS: usize = 2_000;
/// The longest identifier RustGrid takes, in characters (`MAX_TEST_ID_CHARS`).
pub const MAX_TEST_ID_CHARS: usize = 300;
/// The most identifier text one report carries, so a list within the count
/// bound cannot push the gate report past the API's body limit.
const MAX_TEST_ID_BYTES: usize = 256 * 1024;
/// The largest JUnit file the worker reads.
const MAX_REPORT_BYTES: u64 = 32 * 1024 * 1024;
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

/// The JUnit files present before a gate ran, with when each was last
/// written and its length.
#[derive(Debug, Default)]
pub struct ReportSnapshot {
    files: BTreeMap<PathBuf, (SystemTime, u64)>,
}

impl ReportSnapshot {
    /// The candidate reports in the checkout at `root` now.
    pub fn take(root: &Path) -> Self {
        Self {
            files: candidate_reports(root)
                .into_iter()
                .filter_map(|path| {
                    let metadata = fs::symlink_metadata(&path).ok()?;
                    Some((path, (metadata.modified().ok()?, metadata.len())))
                })
                .collect(),
        }
    }

    /// The tests in the reports the gate wrote between `started` and
    /// `finished`, or `None` when it wrote none or one cannot be used.
    pub fn tests_since(
        &self,
        root: &Path,
        started: SystemTime,
        finished: SystemTime,
    ) -> Option<ReportedTests> {
        // File times can lag the clock by a tick of the file system.
        let started = started.checked_sub(CLOCK_SLACK).unwrap_or(started);
        let finished = finished + CLOCK_SLACK;
        let mut written = Vec::new();
        for path in candidate_reports(root) {
            let metadata = fs::symlink_metadata(&path).ok()?;
            let modified = metadata.modified().ok()?;
            if self.files.get(&path) == Some(&(modified, metadata.len())) {
                continue;
            }
            if modified < started || modified > finished {
                continue;
            }
            written.push((path, metadata));
        }
        if written.is_empty() || written.len() > MAX_REPORTS {
            return None;
        }
        let mut ids = BTreeSet::new();
        for (path, metadata) in written {
            if !metadata.is_file() || metadata.len() > MAX_REPORT_BYTES {
                return None;
            }
            let text = fs::read_to_string(&path).ok()?;
            ids.extend(junit_test_ids(&text)?);
        }
        bounded(ids)
    }
}

/// What RustGrid is sent for these identifiers: the list, the count alone
/// when there are more than it takes, or nothing when an identifier is
/// outside its bounds (it refuses a report with one, and a list without it
/// would be partial).
fn bounded(ids: BTreeSet<String>) -> Option<ReportedTests> {
    if ids.is_empty() {
        return None;
    }
    if ids.len() > MAX_TEST_IDS {
        return Some(ReportedTests::Counted(ids.len()));
    }
    let valid = ids.iter().all(|id| {
        !id.trim().is_empty()
            && id.chars().count() <= MAX_TEST_ID_CHARS
            && !id.chars().any(char::is_control)
    });
    let bytes: usize = ids.iter().map(String::len).sum();
    (valid && bytes <= MAX_TEST_ID_BYTES).then(|| ReportedTests::Listed(ids.into_iter().collect()))
}

/// The `.xml` files nextest may have written for the checkout at `root`:
/// under `target/nextest/<profile>/` and `target/<dir>/nextest/<profile>/`
/// (`llvm-cov-target`), a few levels deep. Symbolic links are not followed.
fn candidate_reports(root: &Path) -> Vec<PathBuf> {
    let target = root.join("target");
    if !is_real_dir(&target) {
        return Vec::new();
    }
    let mut nextest_dirs = vec![target.join("nextest")];
    nextest_dirs.extend(
        real_dirs(&target)
            .into_iter()
            .map(|dir| dir.join("nextest")),
    );
    let mut reports = Vec::new();
    for profile in nextest_dirs
        .iter()
        .filter(|dir| is_real_dir(dir))
        .flat_map(|dir| real_dirs(dir))
    {
        collect_xml(&profile, MAX_REPORT_DEPTH, &mut reports);
    }
    reports.sort();
    reports
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

/// The directories in `dir`, not links to directories.
fn real_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn collect_xml(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() && depth > 1 {
            collect_xml(&path, depth - 1, out);
        } else if (kind.is_file() || kind.is_symlink())
            && path.extension().is_some_and(|ext| ext == "xml")
        {
            // A link is listed so that one the gate writes is seen, and then
            // refused as not a plain file.
            out.push(path);
        }
    }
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
                if name == "testcase" {
                    if case.is_some() {
                        return None;
                    }
                    let id = test_id(&attributes)?;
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
            .map(|(_, value)| value.trim())
    };
    let name = get("name").filter(|name| !name.is_empty())?;
    Some(match get("classname").filter(|class| !class.is_empty()) {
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
            rest = rest.trim_start();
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
            let equals = rest.find('=')?;
            let key = rest[..equals].trim();
            if !is_name(key) || attributes.iter().any(|(seen, _)| seen == key) {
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
        let heavy: Vec<String> = (0..1_000).map(|i| format!("{i:0>290}")).collect();
        assert_eq!(bounded(set(heavy)), None);
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn set_modified(path: &Path, at: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rustgrid-agent-test-ids-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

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

    #[test]
    fn an_unreadable_report_the_gate_wrote_lists_nothing() {
        let root = scratch("unreadable");
        let snapshot = ReportSnapshot::take(&root);
        let started = SystemTime::now() - Duration::from_secs(1);
        write(
            &root.join("target/nextest/default/junit.xml"),
            "<testsuites><testcase name='a'/></testsuites>",
        );
        write(&root.join("target/nextest/default/other.xml"), "<truncated");
        let finished = SystemTime::now() + Duration::from_secs(1);
        assert_eq!(snapshot.tests_since(&root, started, finished), None);
        fs::remove_dir_all(&root).unwrap();
    }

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
