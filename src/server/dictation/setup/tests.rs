use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::symlink;

use super::*;
use crate::server::agent_panes::tests::Harness;

/// A file served over `file://` and its pin.
fn pin(path: &Path) -> Pin {
    let bytes = fs::read(path).unwrap();
    Pin {
        url: format!("file://{}", path.display()),
        bytes: bytes.len() as u64,
        sha256: hex(&Sha256::digest(&bytes)),
    }
}

/// An engine archive shaped like the release's: one folder with the
/// program, a library and its short name, and a tool that is not kept.
fn archive(dir: &Path, script: &str, link: &str) -> Pin {
    let root = dir.join("pkg");
    let _ = fs::remove_dir_all(&root);
    let folder = root.join("whisper-bin");
    fs::create_dir_all(&folder).unwrap();
    let program = folder.join("whisper-cli");
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(folder.join("libwhisper.so.1.0"), "lib").unwrap();
    symlink(link, folder.join("libwhisper.so.1")).unwrap();
    fs::write(folder.join("test-vad"), "not kept").unwrap();
    let tarball = dir.join("engine.tar.gz");
    let ok = Command::new("tar")
        .arg("-czf")
        .arg(&tarball)
        .arg("-C")
        .arg(&root)
        .arg("whisper-bin")
        .status()
        .unwrap()
        .success();
    assert!(ok);
    pin(&tarball)
}

const RUNS: &str = "#!/bin/sh\necho usage\n";

fn harness(name: &str) -> Harness {
    let mut h = Harness::new(name);
    let model = h.dir.join("served.bin");
    fs::write(&model, vec![7u8; 4096]).unwrap();
    let engine = archive(&h.dir, RUNS, "libwhisper.so.1.0");
    let setup = &mut h.server.whisper;
    setup.catalog = Catalog {
        engine: Some(engine),
        models: vec![("tiny", pin(&model)), ("small", pin(&model))],
        protocols: "=file",
    };
    setup.path = Some(Default::default());
    setup.cfg.models_dir = Some(h.dir.join("models"));
    h
}

fn answer(h: &mut Harness, req: Request) -> Result<Value> {
    h.server.dictation_answer(req)
}

fn install(h: &mut Harness, model: &str) -> Result<Value> {
    let shown = answer(
        h,
        Request::DictationInstall {
            model: model.into(),
            confirm: None,
        },
    )?;
    answer(
        h,
        Request::DictationInstall {
            model: model.into(),
            confirm: Some(shown["confirm"].as_str().unwrap().into()),
        },
    )
}

/// Wait for the running job to end and return the status.
fn finished(h: &Harness) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = h.server.whisper.status();
        let state = status["job"]["state"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !matches!(state.as_str(), "downloading" | "checking") {
            return status;
        }
        assert!(Instant::now() < deadline, "the install did not end");
        thread::sleep(Duration::from_millis(10));
    }
}

fn own(h: &Harness) -> PathBuf {
    own_engine(&h.server.whisper.config_file).unwrap()
}

/// Files left in `dir` under a temporary name.
fn leftovers(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".perch-"))
            .count()
    })
}

#[test]
fn the_pins_are_well_formed() {
    let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    assert!(ENGINES.iter().all(|e| hash(e.3) && e.2 > 0));
    assert!(MODEL_PINS.iter().all(|m| hash(m.2) && m.1 > 0));
    assert!(MODEL_PINS.iter().map(|m| m.0).eq(MODELS));
    let catalog = Catalog::default();
    assert_eq!(catalog.protocols, "=https");
    assert!(catalog.models.iter().all(|(_, p)| {
        p.url.starts_with("https://huggingface.co/") && p.url.contains(MODEL_REVISION)
    }));
}

#[test]
fn the_plan_is_shown_first_and_installs_engine_and_model() {
    let mut h = harness("dictation-install");
    let before = h.server.whisper.status();
    assert_eq!(before["engine"]["source"], "none");
    assert_eq!(before["engine"]["installable"], true);
    let shown = answer(
        &mut h,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: None,
        },
    )
    .unwrap();
    let items = shown["plan"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1]["bytes"], 4096);
    assert!(items[1]["sha256"].as_str().unwrap().len() == 64);
    assert!(shown["plan"]["bytes"].as_u64().unwrap() > 4096);
    assert!(!own(&h).exists(), "a plan downloads nothing");
    let wrong = answer(
        &mut h,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: Some("0".repeat(64)),
        },
    );
    assert!(wrong.unwrap_err().to_string().contains("plan changed"));
    assert!(h.server.whisper.status()["job"].is_null());

    install(&mut h, "tiny").unwrap();
    let status = finished(&h);
    assert_eq!(status["job"]["state"], "done", "{status}");
    assert_eq!(status["job"]["received"], status["job"]["total"]);
    assert_eq!(status["engine"]["source"], "perch");
    assert_eq!(status["engine"]["version"], ENGINE_VERSION);
    assert_eq!(status["models"][0]["installed"], true);
    assert_eq!(status["models"][0]["removable"], true);
    let program = own(&h);
    assert!(installed(&program));
    let folder = program.parent().unwrap();
    assert!(folder.join("libwhisper.so.1").exists());
    assert!(!folder.join("test-vad").exists());
    assert_eq!(leftovers(folder.parent().unwrap()), 0);
    assert_eq!(leftovers(&h.dir.join("models")), 0);

    // The endpoint's side finds it too.
    let engine = h.server.whisper.engine();
    assert!(engine.own_program().is_some());
    // The engine is there now: only the other model is left to get.
    let more = answer(
        &mut h,
        Request::DictationInstall {
            model: "small".into(),
            confirm: None,
        },
    )
    .unwrap();
    assert_eq!(more["plan"]["items"].as_array().unwrap().len(), 1);
    assert!(
        install(&mut h, "tiny")
            .unwrap_err()
            .to_string()
            .contains("already")
    );

    let after = answer(
        &mut h,
        Request::DictationRemove {
            model: "tiny".into(),
        },
    )
    .unwrap();
    assert_eq!(after["models"][0]["installed"], false);
    assert!(!h.dir.join("models/ggml-tiny.bin.perch.json").exists());
}

#[test]
fn a_wrong_hash_or_size_installs_nothing() {
    for (name, spoil) in [("dictation-hash", 0), ("dictation-size", 1)] {
        let mut h = harness(name);
        let engine = h.server.whisper.catalog.engine.as_mut().unwrap();
        match spoil {
            0 => engine.sha256 = "0".repeat(64),
            _ => engine.bytes += 1,
        }
        install(&mut h, "tiny").unwrap();
        let status = finished(&h);
        assert_eq!(status["job"]["state"], "failed", "{status}");
        assert!(
            status["job"]["error"]
                .as_str()
                .unwrap()
                .contains("nothing was installed")
        );
        assert!(!own(&h).parent().unwrap().exists());
        assert!(!h.dir.join("models/ggml-tiny.bin").exists());
        assert_eq!(leftovers(own(&h).parent().unwrap().parent().unwrap()), 0);
    }
    // A bad model after a good engine: the engine stays, the model does not.
    let mut h = harness("dictation-model-hash");
    h.server.whisper.catalog.models[0].1.sha256 = "0".repeat(64);
    install(&mut h, "tiny").unwrap();
    assert_eq!(finished(&h)["job"]["state"], "failed");
    assert!(installed(&own(&h)));
    assert!(!h.dir.join("models/ggml-tiny.bin").exists());
    assert_eq!(leftovers(&h.dir.join("models")), 0);
}

#[test]
fn an_engine_that_does_not_run_or_links_outside_is_not_kept() {
    for (name, script, link) in [
        (
            "dictation-broken",
            "#!/bin/sh\necho no libgomp >&2\nexit 127\n",
            "libwhisper.so.1.0",
        ),
        ("dictation-link", RUNS, "/etc/passwd"),
    ] {
        let mut h = harness(name);
        h.server.whisper.catalog.engine = Some(archive(&h.dir, script, link));
        install(&mut h, "tiny").unwrap();
        let status = finished(&h);
        assert_eq!(status["job"]["state"], "failed", "{status}");
        assert_eq!(status["engine"]["source"], "none");
        assert!(!own(&h).parent().unwrap().exists());
    }
}

#[test]
fn a_model_the_user_put_there_is_not_removed_or_replaced() {
    let mut h = harness("dictation-manual");
    let models = h.dir.join("models");
    fs::create_dir_all(&models).unwrap();
    fs::set_permissions(&models, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(models.join("ggml-tiny.bin"), "mine").unwrap();
    let status = h.server.whisper.status();
    assert_eq!(status["models"][0]["removable"], false);
    let refused = answer(
        &mut h,
        Request::DictationRemove {
            model: "tiny".into(),
        },
    );
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("did not download")
    );
    assert!(
        answer(
            &mut h,
            Request::DictationRemove {
                model: "../x".into()
            }
        )
        .is_err()
    );
    let shown = answer(
        &mut h,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: None,
        },
    )
    .unwrap();
    assert_eq!(
        shown["plan"]["items"].as_array().unwrap().len(),
        1,
        "the engine only"
    );
    assert_eq!(
        fs::read_to_string(models.join("ggml-tiny.bin")).unwrap(),
        "mine"
    );
}

#[test]
fn one_install_at_a_time_and_cancel_leaves_nothing() {
    let mut h = harness("dictation-cancel");
    // A server that starts a download and then says nothing more.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/engine", listener.local_addr().unwrap());
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\nabc");
        thread::sleep(Duration::from_secs(30));
    });
    h.server.whisper.catalog.protocols = "=http";
    h.server.whisper.catalog.engine = Some(Pin {
        url,
        bytes: 100_000,
        sha256: "0".repeat(64),
    });
    install(&mut h, "tiny").unwrap();
    assert!(
        install(&mut h, "tiny")
            .unwrap_err()
            .to_string()
            .contains("already running")
    );
    assert!(
        answer(
            &mut h,
            Request::DictationRemove {
                model: "tiny".into()
            }
        )
        .is_err()
    );
    answer(&mut h, Request::DictationCancel).unwrap();
    let status = finished(&h);
    assert_eq!(status["job"]["state"], "cancelled", "{status}");
    assert!(status["job"]["error"].is_null());
    assert_eq!(leftovers(own(&h).parent().unwrap().parent().unwrap()), 0);
    assert!(answer(&mut h, Request::DictationCancel).is_err());
}

#[test]
fn off_in_config_or_in_a_pane_installs_nothing() {
    let mut h = harness("dictation-refused");
    for req in [
        Request::DictationSetup,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: None,
        },
        Request::DictationCancel,
        Request::DictationRemove {
            model: "tiny".into(),
        },
    ] {
        assert!(req.refused_in_pane(), "{req:?}");
    }
    h.attach_as(3, true);
    h.server.dictation_request(
        3,
        1,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: None,
        },
    );
    assert!(h.server.whisper.status()["job"].is_null());
    h.server.whisper.cfg.enabled = false;
    assert!(
        install(&mut h, "tiny")
            .unwrap_err()
            .to_string()
            .contains("turned off")
    );
    h.server.whisper.cfg.enabled = true;
    assert!(install(&mut h, "../tiny").is_err());
    // A command from config.toml is never replaced: only its model is got.
    h.server.whisper.cfg.command = vec!["/bin/true".into(), "{model}".into()];
    let shown = answer(
        &mut h,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: None,
        },
    )
    .unwrap();
    let items = shown["plan"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["what"], "model");
}

#[test]
fn a_group_writable_models_folder_or_a_planted_note_installs_nothing() {
    let mut h = harness("dictation-shared");
    let models = h.dir.join("models");
    fs::create_dir_all(&models).unwrap();
    fs::set_permissions(&models, fs::Permissions::from_mode(0o770)).unwrap();
    install(&mut h, "tiny").unwrap();
    let status = finished(&h);
    assert_eq!(status["job"]["state"], "failed", "{status}");
    assert!(!models.join("ggml-tiny.bin").exists());

    // A note planted as a link to another file is never written through,
    // and the model it would have described is taken out again.
    fs::set_permissions(&models, fs::Permissions::from_mode(0o700)).unwrap();
    let victim = h.dir.join("victim");
    fs::write(&victim, "keep").unwrap();
    std::os::unix::fs::symlink(&victim, models.join("ggml-small.bin.perch.json")).unwrap();
    install(&mut h, "small").unwrap();
    let status = finished(&h);
    assert_eq!(status["job"]["state"], "failed", "{status}");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    assert!(!models.join("ggml-small.bin").exists());
}

#[test]
fn a_relative_config_folder_offers_no_engine() {
    let mut h = harness("dictation-relative");
    h.server.whisper.config_file = PathBuf::from("perch/config.toml");
    let refused = answer(
        &mut h,
        Request::DictationInstall {
            model: "tiny".into(),
            confirm: None,
        },
    );
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("not an absolute path")
    );
}
