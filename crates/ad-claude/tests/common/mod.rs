use std::path::PathBuf;

pub fn fake_cli() -> PathBuf {
    // Cargo 1.100 moved tests from deps/ to build/<crate>/<hash>/out/.
    // Never fall back to a real CLI on PATH: that can spend the user's plan.
    let exe = std::env::current_exe().unwrap();
    let profile = exe
        .ancestors()
        .find(|p| p.ends_with("build") || p.ends_with("deps"))
        .and_then(std::path::Path::parent)
        .expect("Cargo profile directory");
    let fake = profile
        .join("examples")
        .join(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-claude`",
        fake.display()
    );
    fake
}
