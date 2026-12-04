//! The parts that need no daemon. The endpoint is tested end to end in
//! `server::tests`.

use super::*;

fn header(length: u64) -> [u8; WAV_HEADER] {
    let data = (length - WAV_HEADER as u64) as u32;
    let mut h = Vec::new();
    h.extend(b"RIFF");
    h.extend((data + 36).to_le_bytes());
    h.extend(b"WAVEfmt ");
    h.extend(16u32.to_le_bytes());
    h.extend(1u16.to_le_bytes());
    h.extend(1u16.to_le_bytes());
    h.extend(16_000u32.to_le_bytes());
    h.extend(32_000u32.to_le_bytes());
    h.extend(2u16.to_le_bytes());
    h.extend(16u16.to_le_bytes());
    h.extend(b"data");
    h.extend(data.to_le_bytes());
    h.try_into().unwrap()
}

#[test]
fn only_the_one_wav_shape_passes() {
    assert!(valid_wav(&header(46), 46));
    assert!(valid_wav(&header(32_044), 32_044));
    // The declared sizes must match what is sent.
    assert!(!valid_wav(&header(46), 48));
    // Half a sample, or none.
    assert!(!valid_wav(&header(47), 47));
    assert!(!valid_wav(&header(44), 44));
    assert!(!valid_wav(&header(46), 3));
    for at in [0, 8, 12, 20, 22, 24, 34, 36] {
        let mut bad = header(46);
        bad[at] ^= 1;
        assert!(!valid_wav(&bad, 46), "byte {at}");
    }
}

#[test]
fn a_transcript_is_one_plain_line() {
    assert_eq!(clean(" Make it\n thinner. \n\n"), "Make it thinner.");
    assert_eq!(clean("[BLANK_AUDIO]\n"), "");
    assert_eq!(clean("a\u{1b}[31mb\u{202e}c\td"), "a[31mbc d");
}

#[test]
fn placeholders_are_filled_once() {
    let fill = |arg: &str| {
        substitute(
            arg,
            Path::new("/tmp/{model}.wav"),
            Path::new("/m/ggml-small.bin"),
            "small",
            "de",
        )
    };
    assert_eq!(fill("{audio}"), "/tmp/{model}.wav");
    assert_eq!(
        fill("--m={model}:{size},{language}"),
        "--m=/m/ggml-small.bin:small,de"
    );
    assert_eq!(fill("{other} -f"), "{other} -f");
}

#[test]
fn recordings_are_bounded_per_device_and_in_total() {
    let dictation = Dictation::default();
    let first = dictation.reserve("phone").unwrap();
    assert!(dictation.reserve("phone").is_none());
    let _second = dictation.reserve("laptop").unwrap();
    assert!(dictation.reserve("tablet").is_none());
    drop(first);
    assert!(dictation.reserve("tablet").is_some());
}

#[test]
fn opening_removes_what_a_killed_daemon_left() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("dictation");
    fs::create_dir_all(scratch.join("rec-old")).unwrap();
    fs::write(scratch.join("rec-old/audio.wav"), "left").unwrap();
    Dictation::open(
        &DictationConfig::default(),
        scratch.clone(),
        &scratch.with_file_name("config.toml"),
    );
    assert!(!scratch.exists());
}

#[test]
fn a_relative_engine_is_refused() {
    let engine = |command: &str| Engine {
        own: None,
        cfg: DictationConfig {
            command: vec![command.into()],
            ..DictationConfig::default()
        },
        scratch: PathBuf::new(),
    };
    for command in ["./whisper", "bin/whisper", ""] {
        assert!(engine(command).program().is_err(), "{command:?}");
    }
    assert!(engine("/bin/sh").program().is_ok());
    assert!(engine("sh").program().unwrap().is_absolute());
}
