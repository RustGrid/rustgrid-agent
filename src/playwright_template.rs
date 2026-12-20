//! Playwright browsers that, by the operator's statement, a digest-pinned
//! sandbox template holds.
//!
//! An operator may list which pinned templates carry the browsers of which
//! Playwright version. For a fresh sandbox created from such a template the
//! worker can then skip its own Chromium install. The list is empty by
//! default, which turns this off.
//!
//! What is trusted here is the digest pin and nothing else: the operator
//! names an immutable image, and the worker only creates sandboxes from the
//! template it is configured with. Launching the browser afterwards is a
//! compatibility check. It shows that a Chromium this repository's
//! Playwright resolves can start in the sandbox; it says nothing about which
//! Chromium that was, where it came from, or whether anything was
//! downloaded before the check.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// One template image and the Playwright version whose browsers it holds.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlaywrightTemplate {
    /// A sandbox template pinned by a 64-character `@sha256:` digest.
    pub template: String,
    /// The exact Playwright version whose browsers the image holds.
    pub playwright_version: String,
    /// The guest platform the image is built for, for example `linux/arm64`.
    pub platform: String,
    /// Where the image keeps the browsers when that is not Playwright's
    /// default location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browsers_path: Option<String>,
}

/// Why a sandbox installs its own Chromium instead of using its template's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fallback {
    FeatureOff,
    TemplateNotPinned,
    GuestPlatformUnknown,
    UnknownDigest,
    VersionMismatch,
    WrongPlatform,
    RetainedSandbox,
    GuestPlatformUnverified,
    GuestPlatformMismatch,
    TemplateBrowserNotLaunchable,
}

impl Fallback {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::FeatureOff => "feature_off",
            Self::TemplateNotPinned => "template_not_pinned",
            Self::GuestPlatformUnknown => "guest_platform_unknown",
            Self::UnknownDigest => "unknown_digest",
            Self::VersionMismatch => "version_mismatch",
            Self::WrongPlatform => "wrong_platform",
            Self::RetainedSandbox => "retained_sandbox",
            Self::GuestPlatformUnverified => "guest_platform_unverified",
            Self::GuestPlatformMismatch => "guest_platform_mismatch",
            Self::TemplateBrowserNotLaunchable => "template_browser_not_launchable",
        }
    }
}

/// The 64 hexadecimal characters of a digest-pinned template, in lower case.
pub(crate) fn digest(template: &str) -> Option<String> {
    let (_, value) = template.split_once("@sha256:")?;
    (value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

const ARCHITECTURES: [&str; 2] = ["amd64", "arm64"];

/// `linux/amd64` or `linux/arm64`. Docker documents a Linux guest for every
/// local sandbox, so no other operating system is accepted.
fn is_guest_platform(platform: &str) -> bool {
    platform
        .split_once('/')
        .is_some_and(|(os, architecture)| os == "linux" && ARCHITECTURES.contains(&architecture))
}

fn is_exact_version(version: &str) -> bool {
    let parts = version.split('.').collect::<Vec<_>>();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// Refuses a configuration this module could misread: a tag or short digest,
/// an inexact version, a platform that is not a Linux guest, a relative
/// browser path, or two entries for the same image, version and platform.
pub(crate) fn validate(entries: &[PlaywrightTemplate], guest_platform: Option<&str>) -> Result<()> {
    if let Some(platform) = guest_platform
        && !is_guest_platform(platform)
    {
        bail!("sandbox_guest_platform must be linux/amd64 or linux/arm64, not {platform:?}");
    }
    let mut seen = Vec::new();
    for entry in entries {
        let Some(digest) = digest(&entry.template) else {
            bail!(
                "playwright_templates: template {:?} must be pinned by a 64-character @sha256: digest",
                entry.template
            );
        };
        if !is_exact_version(&entry.playwright_version) {
            bail!(
                "playwright_templates: playwright_version {:?} must be an exact version such as 1.56.1",
                entry.playwright_version
            );
        }
        if !is_guest_platform(&entry.platform) {
            bail!(
                "playwright_templates: platform must be linux/amd64 or linux/arm64, not {:?}",
                entry.platform
            );
        }
        if let Some(path) = &entry.browsers_path
            && (!path.starts_with('/') || path.contains(['\0', '\n']))
        {
            bail!("playwright_templates: browsers_path {path:?} must be an absolute path");
        }
        let key = (
            digest,
            entry.playwright_version.clone(),
            entry.platform.clone(),
        );
        if seen.contains(&key) {
            bail!(
                "playwright_templates: more than one entry for template {:?}, Playwright {} and {}",
                entry.template,
                entry.playwright_version,
                entry.platform
            );
        }
        seen.push(key);
    }
    Ok(())
}

/// The entry for the template a sandbox was created from, the repository's
/// locked Playwright version and the configured guest platform.
///
/// `guest_platform` is the operator's statement of what the sandboxes on
/// this host are. It is never derived from the worker's own operating
/// system or architecture: on a Mac the worker is Darwin and the sandbox is
/// Linux. Templates are compared by digest only, never by tag or name.
pub(crate) fn select<'a>(
    entries: &'a [PlaywrightTemplate],
    template: &str,
    guest_platform: Option<&str>,
    playwright_version: &str,
) -> Result<&'a PlaywrightTemplate, Fallback> {
    if entries.is_empty() {
        return Err(Fallback::FeatureOff);
    }
    let Some(pinned) = digest(template) else {
        return Err(Fallback::TemplateNotPinned);
    };
    let Some(guest_platform) = guest_platform else {
        return Err(Fallback::GuestPlatformUnknown);
    };
    let same_image = entries
        .iter()
        .filter(|entry| digest(&entry.template).as_deref() == Some(pinned.as_str()))
        .collect::<Vec<_>>();
    if same_image.is_empty() {
        return Err(Fallback::UnknownDigest);
    }
    let same_version = same_image
        .into_iter()
        .filter(|entry| entry.playwright_version == playwright_version)
        .collect::<Vec<_>>();
    if same_version.is_empty() {
        return Err(Fallback::VersionMismatch);
    }
    same_version
        .into_iter()
        .find(|entry| entry.platform == guest_platform)
        .ok_or(Fallback::WrongPlatform)
}

/// The platform a guest's `uname -sm` line names, as `os/architecture`;
/// `None` when the line is not one this module knows.
pub(crate) fn platform_of_uname(line: &str) -> Option<String> {
    let mut words = line.split_whitespace();
    let (system, machine) = (words.next()?, words.next()?);
    if words.next().is_some() || system != "Linux" {
        return None;
    }
    let architecture = match machine {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        _ => return None,
    };
    Some(format!("linux/{architecture}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE: &str = "registry.example/browsers@sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const OTHER: &str = "registry.example/browsers@sha256:2222222222222222222222222222222222222222222222222222222222222222";

    fn entry(template: &str, version: &str, platform: &str) -> PlaywrightTemplate {
        PlaywrightTemplate {
            template: template.into(),
            playwright_version: version.into(),
            platform: platform.into(),
            browsers_path: None,
        }
    }

    #[test]
    fn an_empty_list_is_the_feature_turned_off() {
        assert_eq!(
            select(&[], IMAGE, Some("linux/arm64"), "1.56.1"),
            Err(Fallback::FeatureOff)
        );
    }

    #[test]
    fn a_template_matches_only_on_digest_version_and_configured_guest_platform() {
        let entries = [
            entry(IMAGE, "1.55.0", "linux/arm64"),
            entry(IMAGE, "1.56.1", "linux/amd64"),
            entry(IMAGE, "1.56.1", "linux/arm64"),
        ];
        assert_eq!(
            select(&entries, IMAGE, Some("linux/arm64"), "1.56.1"),
            Ok(&entries[2])
        );
        assert_eq!(
            select(&entries, IMAGE, Some("linux/amd64"), "1.56.1"),
            Ok(&entries[1])
        );
        // The same image under another registry name is the same image.
        let mirrored = IMAGE.replace("registry.example", "mirror.example");
        assert_eq!(
            select(&entries, &mirrored, Some("linux/arm64"), "1.56.1"),
            Ok(&entries[2])
        );
        assert_eq!(
            select(&entries, OTHER, Some("linux/arm64"), "1.56.1"),
            Err(Fallback::UnknownDigest)
        );
        assert_eq!(
            select(&entries, IMAGE, Some("linux/arm64"), "1.57.0"),
            Err(Fallback::VersionMismatch)
        );
        assert_eq!(
            select(&entries[..1], IMAGE, Some("linux/amd64"), "1.55.0"),
            Err(Fallback::WrongPlatform)
        );
    }

    #[test]
    fn a_tag_or_a_short_digest_never_matches() {
        let entries = [entry(IMAGE, "1.56.1", "linux/arm64")];
        for template in [
            "registry.example/browsers:latest",
            "registry.example/browsers@sha256:1111",
            "registry.example/browsers",
        ] {
            assert_eq!(
                select(&entries, template, Some("linux/arm64"), "1.56.1"),
                Err(Fallback::TemplateNotPinned),
                "{template}"
            );
        }
    }

    #[test]
    fn an_unconfigured_guest_platform_is_unknown_and_never_guessed() {
        let entries = [
            entry(IMAGE, "1.56.1", "linux/arm64"),
            entry(IMAGE, "1.56.1", "linux/amd64"),
        ];
        assert_eq!(
            select(&entries, IMAGE, None, "1.56.1"),
            Err(Fallback::GuestPlatformUnknown)
        );
    }

    #[test]
    fn every_fallback_has_its_own_name() {
        let all = [
            Fallback::FeatureOff,
            Fallback::TemplateNotPinned,
            Fallback::GuestPlatformUnknown,
            Fallback::UnknownDigest,
            Fallback::VersionMismatch,
            Fallback::WrongPlatform,
            Fallback::RetainedSandbox,
            Fallback::GuestPlatformUnverified,
            Fallback::GuestPlatformMismatch,
            Fallback::TemplateBrowserNotLaunchable,
        ];
        let names = all.iter().map(|f| f.as_str()).collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "feature_off",
                "template_not_pinned",
                "guest_platform_unknown",
                "unknown_digest",
                "version_mismatch",
                "wrong_platform",
                "retained_sandbox",
                "guest_platform_unverified",
                "guest_platform_mismatch",
                "template_browser_not_launchable",
            ]
        );
    }

    #[test]
    fn a_guest_line_names_a_platform_only_for_a_known_linux_machine() {
        assert_eq!(
            platform_of_uname("Linux aarch64\n").as_deref(),
            Some("linux/arm64")
        );
        assert_eq!(
            platform_of_uname("Linux x86_64").as_deref(),
            Some("linux/amd64")
        );
        assert_eq!(platform_of_uname("Darwin arm64"), None);
        assert_eq!(platform_of_uname("Linux riscv64"), None);
        assert_eq!(platform_of_uname("Linux"), None);
        assert_eq!(platform_of_uname("Linux aarch64 extra"), None);
        assert_eq!(platform_of_uname(""), None);
    }

    #[test]
    fn configuration_that_could_be_misread_is_refused() {
        let good = entry(IMAGE, "1.56.1", "linux/arm64");
        assert!(validate(&[], None).is_ok());
        assert!(validate(std::slice::from_ref(&good), Some("linux/arm64")).is_ok());
        assert!(validate(&[good.clone(), entry(IMAGE, "1.57.0", "linux/arm64")], None).is_ok());

        let refused = |entries: &[PlaywrightTemplate], guest: Option<&str>| {
            validate(entries, guest).unwrap_err().to_string()
        };
        assert!(
            refused(&[entry("browsers:latest", "1.56.1", "linux/arm64")], None)
                .contains("64-character @sha256: digest")
        );
        assert!(refused(&[entry(IMAGE, "1.56", "linux/arm64")], None).contains("exact version"));
        assert!(refused(&[entry(IMAGE, "^1.56.1", "linux/arm64")], None).contains("exact version"));
        assert!(
            refused(&[entry(IMAGE, "1.56.1", "darwin/arm64")], None)
                .contains("linux/amd64 or linux/arm64")
        );
        assert!(
            refused(&[entry(IMAGE, "1.56.1", "linux/riscv64")], None)
                .contains("linux/amd64 or linux/arm64")
        );
        assert!(refused(&[], Some("darwin/arm64")).contains("sandbox_guest_platform"));
        assert!(refused(&[], Some("arm64")).contains("sandbox_guest_platform"));
        let mut relative = good.clone();
        relative.browsers_path = Some("browsers".into());
        assert!(refused(&[relative], None).contains("absolute path"));
        let mut upper = good.clone();
        upper.template = IMAGE.to_ascii_uppercase().replace("@SHA256:", "@sha256:");
        assert!(refused(&[good, upper], None).contains("more than one entry"));
    }
}
