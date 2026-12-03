//! The path rules, without a daemon. The endpoints are tested end to end in
//! `server::tests`.

use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

/// A scratch tree: `agent/` is the pane's folder, `outside/` is not, and
/// `home/` stands in for the user's home.
struct Tree {
    _dir: tempfile::TempDir,
    base: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        for name in ["agent", "outside", "home/.ssh", "home/project"] {
            fs::create_dir_all(base.join(name)).unwrap();
        }
        fs::write(base.join("outside/secret"), "outside").unwrap();
        fs::write(base.join("home/.ssh/id_test"), "key").unwrap();
        Self { _dir: dir, base }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.base.join(path)
    }

    fn guard(&self) -> Guard {
        Guard::new(
            Some(self.at("home")),
            vec![self.at("home/.ssh"), self.at("agent/state")],
        )
    }

    fn download(&self, path: &str) -> Checked<String> {
        let (mut file, length) = self.guard().open_download(&self.at("agent"), path, 1024)?;
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text.len() as u64, length);
        Ok(text)
    }

    fn upload(&self, name: &str, dest: Dest, exists: Exists, body: &str) -> Checked<PathBuf> {
        let mut upload = self
            .guard()
            .upload(&self.at("agent"), "abc123", name, dest, exists)?;
        upload.file.write_all(body.as_bytes()).unwrap();
        upload.finish()
    }

    /// Names in a folder, sorted.
    fn list(&self, path: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.at(path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn status<T>(result: Checked<T>) -> u16 {
    match result {
        Ok(_) => 200,
        Err(refusal) => refusal.status,
    }
}

#[test]
fn file_names_are_reduced_to_one_plain_component() {
    for (raw, clean) in [
        ("photo.jpg", "photo.jpg"),
        ("IMG 0042 (1).HEIC", "IMG_0042_(1).HEIC"),
        ("../../etc/passwd", "passwd"),
        ("/etc/shadow", "shadow"),
        ("C:\\Users\\x\\a.txt", "a.txt"),
        (".bashrc", "bashrc"),
        ("..", "upload"),
        ("", "upload"),
        ("a/", "upload"),
        ("--force", "force"),
        ("a\nb\u{202e}gpj.exe", "abgpj.exe"),
        ("$(rm -rf).sh", "_(rm_-rf).sh"),
        ("trailing...", "trailing"),
        ("Grüsse.pdf", "Grüsse.pdf"),
    ] {
        assert_eq!(clean_name(raw), clean, "{raw:?}");
    }
    let long = clean_name(&format!("{}.jpeg", "é".repeat(200)));
    assert!(long.len() <= MAX_NAME && long.ends_with(".jpeg"), "{long}");
    assert!(clean_name(&"x".repeat(500)).len() == MAX_NAME);
}

#[test]
fn queries_decode_strictly() {
    let params = parse_query("name=a%20b%2F+c&exists=rename").unwrap();
    assert_eq!(params["name"], "a b/+c");
    assert_eq!(params["exists"], "rename");
    for bad in ["a=%", "a=%2", "a=%zz", "a=%ff", "a=%00", "a=1&a=2", "a"] {
        assert!(parse_query(bad).is_none(), "{bad}");
    }
    assert_eq!(percent_encode("a b/é?&"), "a%20b%2F%C3%A9%3F%26");
}

#[test]
fn download_names_cannot_break_out_of_the_header() {
    let header = disposition("out/re\"port\r\nSet-Cookie: x\u{202e}.html");
    assert!(!header.contains(['\r', '\n', '\u{202e}']), "{header}");
    assert_eq!(
        header,
        "attachment; filename=\"re_port__Set-Cookie_ x_.html\"; \
         filename*=UTF-8''re%22port__Set-Cookie%3A%20x_.html"
    );
}

#[test]
fn downloads_stay_inside_the_folder() {
    let tree = Tree::new();
    fs::create_dir_all(tree.at("agent/out/deep")).unwrap();
    fs::write(tree.at("agent/out/deep/report.txt"), "report").unwrap();
    assert_eq!(tree.download("out/deep/report.txt").unwrap(), "report");

    for path in [
        "../outside/secret",
        "out/../../outside/secret",
        "./out/deep/report.txt",
        "out//deep/report.txt",
        "",
    ] {
        assert_eq!(status(tree.download(path)), 400, "{path}");
    }
    let absolute = tree.at("outside/secret").display().to_string();
    assert_eq!(status(tree.download(&absolute)), 400);
    assert_eq!(status(tree.download("out/missing")), 404);

    // A symlink that stays inside is followed; one that leaves is not.
    symlink("deep/report.txt", tree.at("agent/out/near")).unwrap();
    assert_eq!(tree.download("out/near").unwrap(), "report");
    symlink(tree.at("outside/secret"), tree.at("agent/file-link")).unwrap();
    symlink("../outside", tree.at("agent/dir-link")).unwrap();
    symlink("/", tree.at("agent/root-link")).unwrap();
    for path in ["file-link", "dir-link/secret", "root-link/etc/hostname"] {
        assert_eq!(status(tree.download(path)), 403, "{path}");
    }
    symlink("loop", tree.at("agent/loop")).unwrap();
    assert_eq!(status(tree.download("loop")), 403);
}

#[test]
fn downloads_are_plain_unprotected_files_within_the_limit() {
    let tree = Tree::new();
    fs::create_dir_all(tree.at("agent/state")).unwrap();
    fs::write(tree.at("agent/state/tokens.toml"), "token").unwrap();
    symlink("state/tokens.toml", tree.at("agent/innocent")).unwrap();
    symlink(tree.at("home/.ssh/id_test"), tree.at("agent/key")).unwrap();
    for path in ["state/tokens.toml", "innocent", "key"] {
        assert_eq!(status(tree.download(path)), 403, "{path}");
    }

    // Folders, FIFOs (without blocking) and sockets are no files.
    fs::create_dir(tree.at("agent/folder")).unwrap();
    let fifo = c_name(tree.at("agent/fifo").as_os_str()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let _socket = std::os::unix::net::UnixListener::bind(tree.at("agent/sock")).unwrap();
    for path in ["folder", "fifo", "sock"] {
        assert_eq!(status(tree.download(path)), 403, "{path}");
    }

    // A hard link can name a file from outside the folder.
    fs::hard_link(tree.at("outside/secret"), tree.at("agent/hard")).unwrap();
    assert_eq!(status(tree.download("hard")), 403);

    fs::write(tree.at("agent/big"), vec![b'x'; 1025]).unwrap();
    assert_eq!(status(tree.download("big")), 413);
}

#[test]
fn some_folders_never_take_part() {
    let tree = Tree::new();
    let guard = tree.guard();
    for folder in [
        PathBuf::from("/"),
        tree.at("home"),
        tree.base.clone(),
        tree.at("home/.ssh"),
    ] {
        assert_eq!(status(guard.root(&folder)), 403, "{}", folder.display());
    }
    // Reached through a symlink, it is the same folder.
    symlink(tree.at("home/.ssh"), tree.at("sneaky")).unwrap();
    symlink(tree.at("home"), tree.at("sneaky-home")).unwrap();
    assert_eq!(status(guard.root(&tree.at("sneaky"))), 403);
    assert_eq!(status(guard.root(&tree.at("sneaky-home"))), 403);
    fs::create_dir(tree.at("two\nlines")).unwrap();
    assert_eq!(status(guard.root(&tree.at("two\nlines"))), 403);
    assert_eq!(status(guard.root(&tree.at("gone"))), 404);
    assert_eq!(
        guard.root(&tree.at("home/project")).unwrap(),
        tree.at("home/project")
    );
}

#[test]
fn the_system_guard_covers_keys_tokens_and_perch_itself() {
    let guard = Guard::system();
    let home = dirs::home_dir().unwrap();
    for path in [
        home.join(".ssh/authorized_keys"),
        home.join(".claude/settings.json"),
        home.join(".claude.json"),
        home.join(".codex/auth.json"),
        crate::config::config_dir().join("config.toml"),
        crate::ipc::state_dir().unwrap().join("tokens.toml"),
        crate::ipc::socket_path("default"),
    ] {
        assert!(guard.blocks(&path), "{}", path.display());
    }
    assert!(!guard.blocks(&home.join("project/src/main.rs")));
}

#[test]
fn uploads_land_in_the_uploads_folder_and_never_overwrite_unasked() {
    let tree = Tree::new();
    let path = tree
        .upload("photo.jpg", Dest::Uploads, Exists::Fail, "one")
        .unwrap();
    assert_eq!(path, tree.at("agent/.perch-uploads/abc123/photo.jpg"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");
    // Data, never a program, and private.
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::read_to_string(tree.at("agent/.perch-uploads/.gitignore")).unwrap(),
        "*\n"
    );

    let again = tree.upload("photo.jpg", Dest::Uploads, Exists::Fail, "two");
    assert_eq!(status(again), 409);
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");

    let kept = tree
        .upload("photo.jpg", Dest::Uploads, Exists::Rename, "two")
        .unwrap();
    assert_eq!(kept, tree.at("agent/.perch-uploads/abc123/photo-2.jpg"));
    let third = tree
        .upload("photo.jpg", Dest::Uploads, Exists::Rename, "three")
        .unwrap();
    assert_eq!(third, tree.at("agent/.perch-uploads/abc123/photo-3.jpg"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "one");

    tree.upload("photo.jpg", Dest::Uploads, Exists::Replace, "new")
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    // No partial files left behind.
    assert_eq!(
        tree.list("agent/.perch-uploads/abc123"),
        ["photo-2.jpg", "photo-3.jpg", "photo.jpg"]
    );
}

#[test]
fn a_name_taken_while_the_body_arrived_is_not_overwritten() {
    let tree = Tree::new();
    let guard = tree.guard();
    let mut upload = guard
        .upload(
            &tree.at("agent"),
            "abc123",
            "late",
            Dest::Folder,
            Exists::Fail,
        )
        .unwrap();
    upload.file.write_all(b"upload").unwrap();
    fs::write(tree.at("agent/late"), "agent").unwrap();
    assert_eq!(status(upload.finish()), 409);
    assert_eq!(fs::read_to_string(tree.at("agent/late")).unwrap(), "agent");
    assert_eq!(tree.list("agent"), ["late"]);
}

#[test]
fn an_unfinished_upload_leaves_nothing() {
    let tree = Tree::new();
    let mut upload = tree
        .guard()
        .upload(
            &tree.at("agent"),
            "abc123",
            "half",
            Dest::Folder,
            Exists::Fail,
        )
        .unwrap();
    upload.file.write_all(b"ha").unwrap();
    assert_eq!(tree.list("agent").len(), 1);
    drop(upload);
    assert!(tree.list("agent").is_empty());
}

#[test]
fn uploads_follow_no_symlink_the_agent_planted() {
    let tree = Tree::new();
    // The uploads folder, or the agent's folder in it, points elsewhere.
    symlink(tree.at("outside"), tree.at("agent/.perch-uploads")).unwrap();
    let escaped = tree.upload("a", Dest::Uploads, Exists::Fail, "x");
    assert_eq!(status(escaped), 403);
    fs::remove_file(tree.at("agent/.perch-uploads")).unwrap();
    fs::create_dir(tree.at("agent/.perch-uploads")).unwrap();
    symlink(tree.at("home/.ssh"), tree.at("agent/.perch-uploads/abc123")).unwrap();
    let escaped = tree.upload("a", Dest::Uploads, Exists::Fail, "x");
    assert_eq!(status(escaped), 403);
    assert_eq!(tree.list("outside"), ["secret"]);
    assert_eq!(tree.list("home/.ssh"), ["id_test"]);

    // The file name is a symlink: taken, and replacing replaces the link.
    symlink(tree.at("outside/secret"), tree.at("agent/notes")).unwrap();
    symlink(tree.at("outside/new"), tree.at("agent/dangling")).unwrap();
    for name in ["notes", "dangling"] {
        let taken = tree.upload(name, Dest::Folder, Exists::Fail, "x");
        assert_eq!(status(taken), 409, "{name}");
        let replaced = tree.upload(name, Dest::Folder, Exists::Replace, "x");
        assert_eq!(status(replaced), 409, "{name}");
    }
    let kept = tree
        .upload("notes", Dest::Folder, Exists::Rename, "kept")
        .unwrap();
    assert_eq!(kept, tree.at("agent/notes-2"));
    assert_eq!(tree.list("outside"), ["secret"]);
    assert_eq!(
        fs::read_to_string(tree.at("outside/secret")).unwrap(),
        "outside"
    );

    fs::create_dir(tree.at("agent/dir")).unwrap();
    let folder = tree.upload("dir", Dest::Folder, Exists::Replace, "x");
    assert_eq!(status(folder), 409);
}

#[test]
fn uploads_never_reach_protected_places() {
    let tree = Tree::new();
    fs::create_dir(tree.at("agent/state")).unwrap();
    let taken = tree.upload("state", Dest::Folder, Exists::Replace, "x");
    assert_eq!(status(taken), 403);
    let guard = Guard::new(None, vec![tree.at("agent/.perch-uploads")]);
    let blocked = guard.upload(
        &tree.at("agent"),
        "abc123",
        "a",
        Dest::Uploads,
        Exists::Fail,
    );
    assert_eq!(status(blocked), 403);
    // An id that is not one perch generates names no folder.
    let odd = tree
        .guard()
        .upload(&tree.at("agent"), "../..", "a", Dest::Uploads, Exists::Fail);
    assert_eq!(status(odd), 500);
}

#[test]
fn a_protected_folder_moved_into_the_agents_folder_stays_protected() {
    let tree = Tree::new();
    let guard = tree.guard();
    fs::rename(tree.at("home/.ssh"), tree.at("agent/notes")).unwrap();
    let moved = guard.open_download(&tree.at("agent"), "notes/id_test", 1024);
    assert_eq!(status(moved), 403);
}

#[test]
fn folders_other_users_can_change_take_no_part() {
    let tree = Tree::new();
    let mode = |path: &str, mode: u32| {
        fs::set_permissions(tree.at(path), fs::Permissions::from_mode(mode)).unwrap();
    };
    // The agent's folder open to everyone, sticky or not.
    for open in [0o777, 0o1777] {
        mode("agent", open);
        assert_eq!(status(tree.download("x")), 403, "{open:o}");
        assert_eq!(
            status(tree.upload("a", Dest::Uploads, Exists::Fail, "x")),
            403
        );
    }
    mode("agent", 0o755);
    // A folder above it that anyone may rename things in.
    fs::create_dir_all(tree.at("shared/project")).unwrap();
    mode("shared", 0o777);
    let guard = tree.guard();
    assert_eq!(status(guard.root(&tree.at("shared/project"))), 403);
    // Sticky like /tmp: only owners rename their entries.
    mode("shared", 0o1777);
    assert!(guard.root(&tree.at("shared/project")).is_ok());

    // An uploads folder someone else could write to is not used.
    fs::create_dir(tree.at("agent/.perch-uploads")).unwrap();
    mode("agent/.perch-uploads", 0o777);
    assert_eq!(
        status(tree.upload("a", Dest::Uploads, Exists::Fail, "x")),
        403
    );
    mode("agent/.perch-uploads", 0o700);
    fs::create_dir(tree.at("agent/.perch-uploads/abc123")).unwrap();
    mode("agent/.perch-uploads/abc123", 0o772);
    assert_eq!(
        status(tree.upload("a", Dest::Uploads, Exists::Fail, "x")),
        403
    );
    mode("agent/.perch-uploads/abc123", 0o700);
    assert!(tree.upload("a", Dest::Uploads, Exists::Fail, "x").is_ok());
}

#[test]
fn transfers_are_bounded_per_device_and_in_total() {
    let files = Arc::new(Files::new(&ServerConfig::default()));
    let request = |device: &str| Request {
        pane: 1,
        op: Op::Download {
            path: "a".into(),
            head: true,
        },
        device: Some(device.into()),
        expect_continue: false,
    };
    let mut slots: Vec<Slot> = (0..MAX_DEVICE_TRANSFERS)
        .map(|_| files.reserve(&request("a")).unwrap())
        .collect();
    assert!(files.reserve(&request("a")).is_none());
    while slots.len() < MAX_TRANSFERS {
        slots.push(files.reserve(&request(&slots.len().to_string())).unwrap());
    }
    assert!(files.reserve(&request("z")).is_none());
    slots.pop();
    assert!(files.reserve(&request("z")).is_some());
    drop(slots);
    assert!(files.running().is_empty());
}
