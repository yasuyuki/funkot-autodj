//! Two copies of the sources may share one Cargo target directory, for example a
//! mutated copy next to the product checkout. Each must run its own bytes.
use std::fs::{self, File, FileTimes};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

/// An edited checkout whose `funkot-core` has only the product's build script and one test.
fn checkout(root: &Path, value: u32) {
    let core = root.join("funkot-core");
    fs::create_dir_all(core.join("src")).unwrap();
    let source = format!("#[test]\nfn value() {{ assert_eq!({value}, 1); }}\n");
    let files = [
        (
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"funkot-core\"]\nresolver = \"2\"\n",
        ),
        (
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"funkot-core\"\nversion = \"0.0.0\"\n",
        ),
        (
            core.join("Cargo.toml"),
            "[package]\nname = \"funkot-core\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
        ),
        (core.join("src/lib.rs"), source.as_str()),
        (core.join("build.rs"), include_str!("../build.rs")),
    ];
    // Older than every build, so modification times cannot tell the copies apart.
    let old = FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(86_400));
    for (path, text) in files {
        fs::write(&path, text).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(old)
            .unwrap();
    }
    // With a commit and an uncommitted file, the build script has every path it watches
    // and records no revision, as in a checkout someone is working in.
    for args in [
        &["init", "-q"] as &[&str],
        &["add", "."],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "test",
        ],
    ] {
        let mut git = Command::new("git");
        git.arg("-C").arg(root).args(args);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        assert!(git.status().unwrap().success(), "git {args:?}");
    }
    fs::write(root.join("note"), "").unwrap();
}

/// Whether the checkout's own test passes with the shared target directory.
fn passes(root: &Path, target: &Path) -> bool {
    let output = Command::new(env!("CARGO"))
        .args(["test", "--offline", "--locked", "--lib"])
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target)
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("test value ... ok") || text.contains("test value ... FAILED"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.status.success()
}

#[test]
fn each_copy_of_the_sources_runs_its_own_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (original, mutant) = (dir.path().join("original"), dir.path().join("mutant"));
    let target = dir.path().join("target");
    checkout(&original, 1);
    checkout(&mutant, 2);
    let results = [&original, &mutant, &original].map(|root| passes(root, &target));
    assert_eq!(
        results,
        [true, false, true],
        "original, mutant, original again"
    );
}
