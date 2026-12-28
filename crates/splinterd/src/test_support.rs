//! Shared fixtures for daemon unit and integration tests.

use std::path::{Path, PathBuf};

fn profile_directory(binary: &Path) -> Option<&Path> {
    let directory = binary.parent()?;
    if directory.ends_with("deps") {
        return directory.parent();
    }
    // Cargo 1.101 runs tests in <profile>/build/splinterd/<unit>/out.
    if directory.ends_with("out") {
        let package = directory.parent()?.parent()?;
        if package.ends_with("build/splinterd") {
            return package.parent()?.parent();
        }
    }
    None
}

/// Return the helper built in the same workspace profile as this test.
///
/// # Panics
///
/// Panics for an unknown Cargo layout or a missing workspace helper.
#[must_use]
pub fn pty_helper() -> PathBuf {
    let binary = std::env::current_exe().expect("locate daemon test executable");
    let profile = profile_directory(&binary)
        .unwrap_or_else(|| panic!("unknown Cargo test layout: {}", binary.display()));
    let helper = profile.join(splinterm_pty::HELPER_EXECUTABLE);
    assert!(
        helper.is_file(),
        "build the workspace helper before running splinterd tests: {}",
        helper.display()
    );
    helper
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_cargo_layouts_resolve_to_the_same_profile() {
        let profile = Path::new("/custom/target/x86_64-unknown-linux-gnu/release");
        for suffix in [
            "deps/splinterd-abc",
            "build/splinterd/abc/out/splinterd-abc",
        ] {
            assert_eq!(profile_directory(&profile.join(suffix)), Some(profile));
        }
    }

    #[test]
    fn unrelated_executables_have_no_helper_directory() {
        for path in [
            "/usr/bin/splinterd",
            "/tmp/build/other/abc/out/test",
            "/tmp/unrelated/splinterd/abc/out/test",
        ] {
            assert_eq!(profile_directory(Path::new(path)), None);
        }
    }
}
