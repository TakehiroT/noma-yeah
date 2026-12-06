use std::fmt::Write as _;

use sha2::{Digest, Sha256};
use wav_silence_normalizer_lib::audio::normalize::{normalize_file, NormalizeConfig};
use wav_silence_normalizer_lib::audio::riff::RiffFile;

const FIXTURE: &[u8] = include_bytes!("../fixtures/metadata.wav");
const FIXTURE_SHA256: &str = "9a9c9dc4bcd49c51a3a179a71ee0c2834dd56e080703b634d0c91f6faf43ed19";

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("writing to a string cannot fail");
            hex
        })
}

#[test]
fn tracked_wav_stays_unchanged_and_preserves_metadata_at_the_reported_output() {
    assert_eq!(sha256(FIXTURE), FIXTURE_SHA256, "fixture identity changed");
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("metadata.wav");
    let output = directory.path().join("metadata.nomayeah.wav");
    std::fs::write(&input, FIXTURE).unwrap();

    let report = normalize_file(&input, &output, &NormalizeConfig::default()).unwrap();

    let input_after = std::fs::read(&input).unwrap();
    assert_eq!(sha256(&input_after), FIXTURE_SHA256);
    assert_eq!(input_after, FIXTURE);
    assert_eq!(report.output_path, output.display().to_string());
    assert!(output.is_file());

    let source = RiffFile::read(&input).unwrap();
    let result = RiffFile::read(&output).unwrap();
    for id in [*b"bext", *b"iXML"] {
        let expected = source.chunks.iter().find(|chunk| chunk.id == id).unwrap();
        let actual = result.chunks.iter().find(|chunk| chunk.id == id).unwrap();
        assert_eq!(actual.payload, expected.payload, "metadata payload changed");
        assert!(report.preserved_chunks.contains(&actual.id_str()));
    }
}
