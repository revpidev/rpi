//! Shared packaging of the first-party native (L0) extension fixtures for
//! the integration tests that load real cdylibs (`multi_native_plugins_load`,
//! `native_same_path_reload`).
//!
//! The cdylibs are built by the workspace build step of
//! `scripts/run-gates.sh` (`cargo build --workspace --lib --bins`) before
//! its test step, and by the `windows-tests` workflow's own build step
//! before its test step (`cargo test -p rpi-ext-host` does not build
//! cdylibs of non-dependency crates). A missing artifact is a hard failure,
//! never a silent skip (TE49 FR-A: no skip path).
//!
//! KI-21: `cargo build` names a cdylib after the target (`lib<name>.so`,
//! `lib<name>.dylib`, `<name>.dll`), while the checked-in manifests name the
//! `.so` file on every platform. The release packaging
//! (`.github/workflows/build.yml`) lands the artifact under the manifest's
//! `native` filename and the loader resolves a package through that name;
//! the fixtures follow the same rule, so one packaging serves every target.

use std::path::{Path, PathBuf};
use std::sync::Once;

/// The workspace root (the parent of `crates/`) of the crate under test.
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

/// The debug-profile cdylib artifact of a workspace crate, as `cargo build`
/// names it for the target (`CARGO_TARGET_DIR` respected).
pub fn debug_cdylib(crate_name: &str) -> PathBuf {
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root().join("target"));
    target_dir.join("debug").join(format!(
        "{}{}.{}",
        std::env::consts::DLL_PREFIX,
        crate_name.replace('-', "_"),
        std::env::consts::DLL_EXTENSION
    ))
}

/// Package `crates/rpi-ext-<spec>` (its checked-in manifest plus the debug
/// cdylib from `target/debug`) for loading; returns the package directory.
/// Hard-fails when the cdylib is missing (the pre-TE49 silent skip hid the
/// tests).
pub fn package(tag: &str, spec: &str) -> PathBuf {
    let crate_name = format!("rpi-ext-{spec}");
    let cdylib = debug_cdylib(&crate_name);
    assert!(
        cdylib.is_file(),
        "cdylib missing at {} — build it first: cargo build -p {crate_name}",
        cdylib.display()
    );
    package_from(tag, &crate_name, &cdylib)
}

/// Package the crate `crates/<crate_name>` with the cdylib at `cdylib`,
/// whatever its on-disk name: the carrier lands under the file name the
/// crate's manifest declares in `native`, as the release packaging does.
pub fn package_from(tag: &str, crate_name: &str, cdylib: &Path) -> PathBuf {
    // Earlier runs cannot clean up after themselves on Windows (see
    // [`sweep_stale_packages`]); the sweep runs once per process, before the
    // first package of this run exists.
    SWEEP.call_once(sweep_stale_packages);

    let manifest_path = workspace_root()
        .join("crates")
        .join(crate_name)
        .join("rpi-extension.json");
    assert!(
        manifest_path.is_file(),
        "plugin manifest missing at {}",
        manifest_path.display()
    );
    let manifest = std::fs::read_to_string(&manifest_path).expect("read crate manifest");
    let native =
        serde_json::from_str::<serde_json::Value>(&manifest).expect("manifest json")["native"]
            .as_str()
            .expect("manifest `native` file name")
            .to_owned();

    let dir = std::env::temp_dir().join(format!(
        "rpi-native-fixture-{tag}-{crate_name}-{}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0),
        std::process::id()
    ));
    let carrier = dir.join(&native);
    if let Some(parent) = carrier.parent() {
        std::fs::create_dir_all(parent).expect("temp package dir");
    }
    std::fs::copy(cdylib, &carrier).expect("copy cdylib under the manifest's native name");
    std::fs::write(dir.join("rpi-extension.json"), manifest).expect("copy manifest");
    dir
}

static SWEEP: Once = Once::new();

/// A package directory at least this old belongs to an earlier run: no
/// test waits more than a few seconds between packaging and loading.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Remove the package directories earlier processes left in the temp dir.
///
/// A loaded library is kept mapped for the process lifetime
/// (`rpi_ext_host::native`), and on Windows a mapped DLL cannot be deleted,
/// so the tests' own cleanup cannot remove their carriers there; without
/// this sweep every run would leave three cdylib copies behind (the KI-08
/// shape). The current process keeps its own packages (its tests may have
/// loaded them already), and a package of another process is removed only
/// once it is at least [`STALE_AFTER`] old: under a per-test-process runner
/// (`cargo nextest`) or two concurrent runs, another process's fresh
/// package may still be waiting to be loaded. Only this test binary uses
/// the `rpi-native-fixture-` prefix.
fn sweep_stale_packages() {
    sweep_stale_packages_in(&std::env::temp_dir(), std::time::SystemTime::now());
}

/// [`sweep_stale_packages`] over the package entries of `root` as of `now`
/// (a package dated in the future, e.g. by clock skew, counts as fresh).
fn sweep_stale_packages_in(root: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let current_pid = std::process::id().to_string();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // `rpi-native-fixture-<tag>-<crate>-<nanos>-<pid>`.
        let another_process = name.starts_with("rpi-native-fixture-")
            && matches!(name.rsplit_once('-'), Some((_, pid)) if pid != current_pid);
        let is_stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_AFTER);
        if another_process && is_stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo build` names a cdylib after the target; the helper follows
    /// `std::env::consts` (KI-21: the fixtures used to hardcode the `.so`
    /// name, which does not exist as an artifact on Windows or macOS).
    #[test]
    fn debug_cdylib_follows_the_target_naming() {
        let path = debug_cdylib("rpi-ext-smart-fetch");
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(&*format!(
                "{}rpi_ext_smart_fetch.{}",
                std::env::consts::DLL_PREFIX,
                std::env::consts::DLL_EXTENSION
            ))
        );
        assert_eq!(
            path.parent().and_then(Path::file_name),
            Some(std::ffi::OsStr::new("debug"))
        );
    }

    /// The carrier lands under the manifest's `native` file name whatever
    /// its on-disk name (the Windows shape: a `rpi_ext_todo.dll` artifact is
    /// packaged as `librpi_ext_todo.so`, the name the checked-in manifest
    /// declares). The stub carries a `.stub` suffix: it is not a library.
    #[test]
    fn package_lands_the_cdylib_under_the_manifest_native_name() {
        let cdylib =
            std::env::temp_dir().join(format!("rpi_ext_todo-fixture-{}.stub", std::process::id()));
        std::fs::write(&cdylib, b"carrier bytes").expect("stub cdylib");

        let dir = package_from("unit", "rpi-ext-todo", &cdylib);
        assert_eq!(
            std::fs::read(dir.join("librpi_ext_todo.so")).expect("landed under the native name"),
            b"carrier bytes"
        );
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("rpi-extension.json")).expect("manifest copy"),
        )
        .expect("manifest json");
        assert_eq!(manifest["native"], "librpi_ext_todo.so");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&cdylib);
    }

    /// The sweep removes only what an earlier run left: another process's
    /// fresh package (a concurrent run under a per-test-process runner may
    /// not have loaded it yet) and this process's own packages stay; another
    /// process's package goes once it is [`STALE_AFTER`] old. The sweep runs
    /// over a private root, so the test never touches real packages.
    #[test]
    fn sweep_spares_fresh_packages_of_other_processes() {
        let root =
            std::env::temp_dir().join(format!("rpi-ext-host-fixture-sweep-{}", std::process::id()));
        let foreign = root.join("rpi-native-fixture-f-rpi-ext-todo-1-999999997");
        let own = root.join(format!(
            "rpi-native-fixture-o-rpi-ext-todo-1-{}",
            std::process::id()
        ));
        for dir in [&foreign, &own] {
            std::fs::create_dir_all(dir).expect("sweep fixture dir");
            std::fs::write(dir.join("librpi_ext_todo.so"), b"carrier").expect("sweep carrier");
        }

        // Now: nothing is old enough to go.
        sweep_stale_packages_in(&root, std::time::SystemTime::now());
        assert!(
            foreign.is_dir(),
            "another process's fresh package must not be swept"
        );
        assert!(own.is_dir(), "this process's own package must not be swept");

        // Later: the other process's package is stale, this process's is
        // kept regardless of age.
        sweep_stale_packages_in(&root, std::time::SystemTime::now() + STALE_AFTER * 2);
        assert!(
            !foreign.is_dir(),
            "another process's old package must be swept"
        );
        assert!(own.is_dir(), "this process's own package must not be swept");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `package` of a crate whose cdylib was not built is a hard failure
    /// naming the build command (TE49 FR-A: no skip path).
    #[test]
    fn package_of_an_unbuilt_crate_fails_with_the_build_hint() {
        let result = std::panic::catch_unwind(|| package("unit-missing", "no-such-crate"));
        let panic = result.expect_err("an unbuilt crate must panic");
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        assert!(
            message.contains("cdylib missing at")
                && message.contains("cargo build -p rpi-ext-no-such-crate"),
            "{message}"
        );
    }
}
