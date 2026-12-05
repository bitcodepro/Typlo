pub use crate::update_package::Update;
use crate::{config, unix_desktop, update_package};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::{CString, c_char},
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

const EXECUTABLE: &str = "Contents/MacOS/Typlo";
const RESOURCE_LINK: &str = "Contents/MacOS/resources";
const RESOURCE_TARGET: &str = "../Resources/resources";
const BUNDLE_ID: &str = "com.bitcodepro.typlo";
const EXPANDED_LIMIT: u64 = 256 * 1024 * 1024;

pub fn check() -> io::Result<Option<Update>> {
    update_package::check_with_asset(env!("CARGO_PKG_VERSION"), |tag| {
        format!("typlo-macos-arm64-{tag}.tar.gz")
    })
}

fn installed_bundle() -> io::Result<PathBuf> {
    let executable = std::env::current_exe()?;
    if !executable.ends_with(EXECUTABLE) {
        return Err(io::Error::other(
            "Open Typlo.app from Applications before installing an update.",
        ));
    }
    executable
        .ancestors()
        .nth(3)
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .map(Path::to_owned)
        .ok_or_else(|| io::Error::other("Cannot locate the installed Typlo.app"))
}

pub fn settings_executable(version: &str) -> io::Result<PathBuf> {
    let bundle = installed_bundle()?;
    verify_identity(&bundle, version)?;
    Ok(bundle.join(EXECUTABLE))
}

pub fn spawn_installer(update: &Update) -> io::Result<()> {
    let bundle = installed_bundle()?;
    let parent = bundle
        .parent()
        .ok_or_else(|| io::Error::other("Missing application directory"))?;
    let profile = config::profile();
    fs::create_dir_all(&profile)?;
    let lock = unix_desktop::lock_file(&profile.join("macos-update.lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    verify_identity(&bundle, env!("CARGO_PKG_VERSION"))?;
    let approved = check()?
        .filter(|candidate| {
            candidate.version == update.version && candidate.sha256 == update.sha256
        })
        .ok_or_else(|| io::Error::other("The selected Typlo update is no longer available"))?;
    let work = tempfile::Builder::new()
        .prefix(".typlo-update-")
        .tempdir_in(parent)?;
    let archive = work.path().join("update.tar.gz");
    update_package::download(&approved.url, &archive, update_package::MAX_PACKAGE, 120)?;
    let replacement = unpack(&archive, work.path(), &approved.version, &approved.sha256)?;
    activate(work, &bundle, &replacement, &profile)
}

fn activate(
    work: tempfile::TempDir,
    bundle: &Path,
    replacement: &Path,
    profile: &Path,
) -> io::Result<()> {
    let resident = bundle.join(EXECUTABLE);
    unix_desktop::request_shutdown(profile)?;
    unix_desktop::wait_for_exit(profile, Duration::from_secs(6))?;
    if let Err(error) = swap(bundle, replacement) {
        return Err(restart_previous(profile, &resident, error));
    }
    if let Err(error) = unix_desktop::spawn_ready(&resident, profile) {
        if let Err(restore) = swap(bundle, replacement) {
            let backup = work.keep();
            return Err(io::Error::other(format!(
                "Update failed ({error}); bundle rollback failed ({restore}). Previous bundle: {}",
                backup.join("Typlo.app").display(),
            )));
        }
        return Err(restart_previous(profile, &resident, error));
    }
    Ok(())
}

fn restart_previous(profile: &Path, executable: &Path, error: io::Error) -> io::Error {
    let restarted = unix_desktop::spawn_ready(executable, profile);
    io::Error::other(match restarted {
        Ok(()) => format!("Update failed ({error}). The previous Typlo version is running."),
        Err(restart) => format!(
            "Update failed ({error}). The previous bundle is in place; restart failed ({restart})."
        ),
    })
}

fn swap(left: &Path, right: &Path) -> io::Result<()> {
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
    }
    const RENAME_SWAP: u32 = 0x0000_0002;
    let left = CString::new(left.as_os_str().as_bytes())?;
    let right = CString::new(right.as_os_str().as_bytes())?;
    if unsafe { renamex_np(left.as_ptr(), right.as_ptr(), RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn verify_package(archive: &Path, version: &str, digest: &str) -> io::Result<()> {
    let work = tempfile::tempdir()?;
    unpack(archive, work.path(), version, digest)?;
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn unpack(archive: &Path, destination: &Path, version: &str, digest: &str) -> io::Result<PathBuf> {
    if update_package::version(version).is_none() {
        return Err(invalid("Invalid macOS update version"));
    }
    let mut file = File::open(archive)?;
    if file.metadata()?.len() > update_package::MAX_PACKAGE {
        return Err(invalid("macOS update archive exceeds its size limit"));
    }
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    if format!("{:x}", hash.finalize()) != digest {
        return Err(invalid("macOS update SHA-256 does not match"));
    }
    file.rewind()?;

    let mut archive = tar::Archive::new(GzDecoder::new(file).take(EXPANDED_LIMIT + 1));
    let mut seen = HashSet::new();
    let mut remaining = EXPANDED_LIMIT;
    let bundle = destination.join("Typlo.app");
    let mut resource_link = false;
    for result in archive.entries()? {
        let mut entry = result?;
        let name = entry.path()?.into_owned();
        if name
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
            || !seen.insert(name.clone())
            || seen.len() > 512
        {
            return Err(invalid("Invalid or duplicate macOS archive path"));
        }
        remaining = remaining
            .checked_sub(entry.size())
            .ok_or_else(|| invalid("macOS update is too large"))?;
        let kind = entry.header().entry_type();
        // Older releases contain AppleDouble metadata from macOS tar. The
        // code signature covers the bundle files, not these tar sidecars.
        if kind.is_file()
            && (matches!(
                name.to_str(),
                Some("README.md" | "LICENSE" | "._README.md" | "._LICENSE")
            ) || (name.starts_with("Typlo.app/Contents/Resources")
                && name
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("._"))))
        {
            continue;
        }
        let relative = name
            .strip_prefix("Typlo.app")
            .map_err(|_| invalid("Unexpected macOS archive entry"))?;
        if relative == Path::new(RESOURCE_LINK) {
            if !kind.is_symlink()
                || entry.link_name()?.as_deref() != Some(Path::new(RESOURCE_TARGET))
            {
                return Err(invalid("Invalid resource link in Typlo.app"));
            }
            resource_link = true;
            continue;
        }
        let target = bundle.join(relative);
        if kind.is_dir()
            && (matches!(
                relative.to_str(),
                Some("" | "Contents" | "Contents/MacOS" | "Contents/_CodeSignature")
            ) || relative.starts_with("Contents/Resources"))
        {
            fs::create_dir_all(&target)?;
        } else if kind.is_file()
            && (matches!(
                relative.to_str(),
                Some(EXECUTABLE | "Contents/Info.plist" | "Contents/_CodeSignature/CodeResources")
            ) || relative.starts_with("Contents/Resources"))
        {
            fs::create_dir_all(
                target
                    .parent()
                    .ok_or_else(|| invalid("Missing archive entry parent"))?,
            )?;
            let mut output = File::options().write(true).create_new(true).open(&target)?;
            io::copy(&mut entry, &mut output)?;
            if relative == Path::new(EXECUTABLE) {
                output.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
        } else {
            return Err(invalid("Unexpected file or link in Typlo.app"));
        }
    }
    if !resource_link {
        return Err(invalid("Typlo.app is missing its resource link"));
    }
    std::os::unix::fs::symlink(RESOURCE_TARGET, bundle.join(RESOURCE_LINK))?;
    verify_identity(&bundle, version)?;
    Ok(bundle)
}

fn verify_identity(bundle: &Path, version: &str) -> io::Result<()> {
    let plist = bundle.join("Contents/Info.plist");
    for (key, expected) in [
        ("CFBundleIdentifier", BUNDLE_ID),
        ("CFBundleExecutable", "Typlo"),
        ("CFBundleShortVersionString", version),
    ] {
        let output = Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", &format!("Print {key}")])
            .arg(&plist)
            .output()?;
        if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != expected {
            return Err(invalid("Unexpected Typlo.app identity or version"));
        }
    }
    let mut header = [0; 8];
    File::open(bundle.join(EXECUTABLE))?.read_exact(&mut header)?;
    if header != [0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1] {
        return Err(invalid(
            "Typlo.app does not contain an Apple Silicon executable",
        ));
    }
    let signature = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(bundle)
        .output()?;
    if !signature.status.success() {
        return Err(invalid("Typlo.app signature verification failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_swap_is_reversible() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("Installed.app");
        let staged = root.path().join("Staged.app");
        fs::create_dir(&installed).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(installed.join("version"), "previous").unwrap();
        fs::write(staged.join("version"), "new").unwrap();
        swap(&installed, &staged).unwrap();
        assert_eq!(
            fs::read_to_string(installed.join("version")).unwrap(),
            "new"
        );
        swap(&installed, &staged).unwrap();
        assert_eq!(
            fs::read_to_string(installed.join("version")).unwrap(),
            "previous"
        );
    }

    #[test]
    fn failed_start_restores_and_restarts_the_previous_bundle() {
        let root = tempfile::tempdir().unwrap();
        let previous = root.path().join("Typlo.app");
        let profile = root.path().join("profile");
        fs::create_dir(&profile).unwrap();
        let work = tempfile::tempdir_in(root.path()).unwrap();
        let replacement = work.path().join("Typlo.app");
        for (bundle, script) in [
            (&previous, "#!/bin/sh\nprintf ready > \"$3\"\nsleep 1\n"),
            (
                &replacement,
                "#!/bin/sh\nprintf ready > \"$3\"\nsleep 0.1\nexit 12\n",
            ),
        ] {
            let binary = bundle.join(EXECUTABLE);
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            fs::write(&binary, script).unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let error = activate(work, &previous, &replacement, &profile).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("previous Typlo version is running")
        );
        assert!(
            fs::read_to_string(previous.join(EXECUTABLE))
                .unwrap()
                .contains("printf ready")
        );
    }

    #[test]
    fn package_rejects_a_hard_link_even_with_the_expected_digest() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("bad.tar.gz");
        let gzip = flate2::write::GzEncoder::new(
            File::create(&package).unwrap(),
            flate2::Compression::fast(),
        );
        let mut archive = tar::Builder::new(gzip);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Link);
        header.set_size(0);
        archive
            .append_link(&mut header, "Typlo.app/Contents/MacOS/Typlo", "other")
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap();
        let digest = format!("{:x}", Sha256::digest(fs::read(&package).unwrap()));
        let error = unpack(&package, root.path(), "1.2.3", &digest).unwrap_err();
        assert!(error.to_string().contains("Unexpected file or link"));
    }
}
