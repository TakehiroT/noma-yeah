//! Shared release contracts: tag formats, asset naming, LGPL source/legal lists, and SHA-256 helpers.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use sha2::{Digest, Sha256};

pub const TAG_PREFIX: &str = "v";

/// Approved public GitHub repository for official releases (`<owner>/<name>`).
pub const APPROVED_RELEASE_REPOSITORY: &str = "nayuengin/noma-yeah";

/// Number of release assets under the NSIS-only contract (1 NSIS installer + 1 LGPL relink kit).
pub const EXPECTED_ASSET_COUNT: usize = 2;

/// LGPL Rust crates whose complete source must be bundled into the relink kit.
pub const SOURCE_PACKAGES: [&str; 2] = ["mp3lame-encoder", "mp3lame-sys"];

/// Legal and relinking documents embedded under `legal/` inside the relink kit.
pub const RELINK_KIT_LEGAL_FILES: [&str; 7] = [
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "docs/WINDOWS_RELINK.md",
    "licenses/GNU-LGPL-2.0.txt",
    "licenses/GNU-LGPL-2.1.txt",
    "licenses/GNU-LGPL-3.0.txt",
    "licenses/GNU-GPL-3.0.txt",
];

const SHA256_BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    /// Production release tags: `vX.Y.Z` (no prerelease suffix).
    Stable,
    /// Single-step tools (`collect-assets`, `sync-assets`): allows `-prerelease` suffixes.
    AnySemver,
}

/// Validates a release tag and returns its version component (`X.Y.Z` or `X.Y.Z-pre`).
pub fn parse_release_tag(tag: &str, kind: TagKind) -> Result<&str, String> {
    let Some(version) = tag.strip_prefix(TAG_PREFIX) else {
        return Err(format!("release tag has an unsupported format: {tag}"));
    };
    if !is_valid_version(version, kind) {
        return Err(format!("release tag has an unsupported format: {tag}"));
    }
    Ok(version)
}

pub fn is_valid_version(version: &str, kind: TagKind) -> bool {
    let (core, prerelease) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };

    let mut segments = core.split('.');
    let valid_core = matches!(
        (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ),
        (Some(major), Some(minor), Some(patch), None)
            if !major.is_empty()
                && !minor.is_empty()
                && !patch.is_empty()
                && major.bytes().all(|b| b.is_ascii_digit())
                && minor.bytes().all(|b| b.is_ascii_digit())
                && patch.bytes().all(|b| b.is_ascii_digit())
    );
    if !valid_core {
        return false;
    }

    match (kind, prerelease) {
        (_, None) => true,
        (TagKind::Stable, Some(_)) => false,
        (TagKind::AnySemver, Some(pre)) => {
            !pre.is_empty()
                && pre
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        }
    }
}

/// Validates a `<owner>/<name>` GitHub repository slug without `.` or `..` segments.
pub fn validate_repo_slug(repo: &str) -> Result<(&str, &str), String> {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "GitHub repository has an unsupported format: {repo}"
        ));
    };
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if !valid_segment(owner) || !valid_segment(name) {
        return Err(format!(
            "GitHub repository has an unsupported format: {repo}"
        ));
    }
    Ok((owner, name))
}

pub fn expected_nsis_asset_name(product_name: &str, version: &str) -> String {
    format!("{product_name}_{version}_x64-setup.exe")
}

pub fn expected_relink_kit_asset_name(tag: &str) -> String {
    format!("{tag}-lgpl-relink-kit.zip")
}

pub fn expected_asset_names(
    product_name: &str,
    version: &str,
    tag: &str,
) -> [String; EXPECTED_ASSET_COUNT] {
    [
        expected_nsis_asset_name(product_name, version),
        expected_relink_kit_asset_name(tag),
    ]
}

/// Mirrors GitHub's release-asset filename normalization (spaces become periods).
pub fn github_normalized_name(name: &str) -> String {
    name.replace(' ', ".")
}

pub fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_sha256_digest(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(is_valid_sha256_hex)
}

#[cfg(test)]
pub fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_lower_hex(&digest)
}

pub fn sha256_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|error| format!("cannot open {} for SHA-256: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; SHA256_BUFFER_SIZE];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot read {} for SHA-256: {error}", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(encode_lower_hex(&hasher.finalize()))
}

pub fn sha256_digest(path: &Path) -> Result<String, String> {
    Ok(format!("sha256:{}", sha256_hex(path)?))
}

fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stable_and_prerelease_tags_according_to_tag_kind() {
        assert_eq!(
            parse_release_tag("v1.4.1", TagKind::Stable).unwrap(),
            "1.4.1"
        );
        assert_eq!(
            parse_release_tag("v1.4.1", TagKind::AnySemver).unwrap(),
            "1.4.1"
        );
        assert_eq!(
            parse_release_tag("v1.4.1-rc.1", TagKind::AnySemver).unwrap(),
            "1.4.1-rc.1"
        );

        assert!(parse_release_tag("v1.4.1-rc.1", TagKind::Stable).is_err());
        for bad in [
            "wav-silence-normalizer-v1.4.1",
            "1.4.1",
            "v1.4",
            "v1.4.1.0",
            "v1.4.1-",
            "v1.4.1+build",
            "v1.4.1-rc_1",
            "vv1.4.1",
            "other-v1.4.1",
        ] {
            assert!(
                parse_release_tag(bad, TagKind::AnySemver).is_err(),
                "expected tag `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn validates_github_repo_slugs() {
        assert_eq!(
            validate_repo_slug("nayuengin/noma-yeah").unwrap(),
            ("nayuengin", "noma-yeah")
        );
        for bad in [
            "owner",
            "owner/repo/extra",
            "./repo",
            "../repo",
            "owner/.",
            "owner/..",
            "owner/repo?foo=bar",
            "owner/repo with space",
            "/repo",
            "owner/",
        ] {
            assert!(
                validate_repo_slug(bad).is_err(),
                "expected repo `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn validates_sha256_formats_and_github_dot_normalization() {
        let valid_hex = sha256_bytes(b"hello");
        assert_eq!(
            valid_hex,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert!(is_valid_sha256_hex(&valid_hex));
        assert!(is_valid_sha256_digest(&format!("sha256:{valid_hex}")));
        assert!(!is_valid_sha256_digest(&valid_hex));
        assert!(!is_valid_sha256_digest(&format!(
            "sha256:{}",
            valid_hex.to_ascii_uppercase()
        )));
        assert!(!is_valid_sha256_digest("sha256:abcd"));

        assert_eq!(
            github_normalized_name("WAV Silence Normalizer_1.3.0_x64-setup.exe"),
            "WAV.Silence.Normalizer_1.3.0_x64-setup.exe"
        );
        assert_eq!(
            expected_asset_names("NomaYeah", "1.4.1", "v1.4.1"),
            [
                "NomaYeah_1.4.1_x64-setup.exe".to_owned(),
                "v1.4.1-lgpl-relink-kit.zip".to_owned(),
            ]
        );
    }
}
