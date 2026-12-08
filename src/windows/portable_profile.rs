use std::{
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

const MIGRATION_LOCK: &str = "profile-migration.lock";
const NOT_CONTENT_INDEXED: u32 = 0x2000;
const REPARSE_POINT: u32 = 0x400;

pub(super) fn prepare(profile: &Path) -> io::Result<()> {
    let root = profile
        .parent()
        .ok_or_else(|| io::Error::other("Missing installation folder"))?;
    if profile.try_exists()? {
        return Ok(());
    }
    // The lock only guards the one-time migration. A portable copy may share
    // its folder with other programs, so only a lock file this process
    // created is removed afterwards; an existing file is left alone.
    let path = root.join(MIGRATION_LOCK);
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    let (lock, created) = match options.clone().create_new(true).open(&path) {
        Ok(lock) => (lock, true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (options.open(&path)?, false),
        Err(error) => return Err(error),
    };
    lock.lock()?;
    let result = (|| {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            migrate(&Path::new(&base).join("Typlo-Rust"), profile)?;
        }
        if !profile.try_exists()? {
            fs::create_dir_all(profile)?;
            mark_early(profile);
        }
        Ok(())
    })();
    drop(lock);
    if created {
        let _ = fs::remove_file(&path);
    }
    result
}

/// An early, best-effort mark before Typlo writes anything. Windows may allow
/// creating a folder but refuse to change its attributes; that must not stop
/// the first start or the profile migration. The runtime log is not running
/// yet, so the refusal is not lost but reported later: the resident retries
/// `exclude_from_indexing` on the whole profile right after the log starts
/// and writes a WARN for everything it could not mark.
fn mark_early(path: &Path) {
    let _ = mark_not_indexed(path);
}

#[cfg(test)]
thread_local! {
    static REFUSE_ATTRIBUTES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sets the "not content indexed" mark on one file or folder. Files created
/// in a marked folder inherit it.
fn mark_not_indexed(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    let attributes = fs::symlink_metadata(path)?.file_attributes();
    if attributes & NOT_CONTENT_INDEXED != 0 {
        return Ok(());
    }
    #[cfg(test)]
    if REFUSE_ATTRIBUTES.get() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    if unsafe { SetFileAttributesW(wide.as_ptr(), attributes | NOT_CONTENT_INDEXED) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Marks Typlo's own data folder and everything in it "not content indexed".
/// Windows Search then leaves Typlo's databases, encrypted screenshots and
/// logs alone, so its indexer (SearchProtocolHost) does not open them while
/// Typlo writes, and security software has no access attempt to block. New
/// files inherit the mark from their folder; every start marks files copied
/// in since. Only the profile is touched: a portable copy may sit in
/// Downloads or a shared tools folder whose other files are not Typlo's.
///
/// Returns how many entries could not be marked and the first error, so the
/// caller can log it without stopping the start.
pub(super) fn exclude_from_indexing(profile: &Path) -> (usize, Option<(PathBuf, io::Error)>) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    type Failed = (usize, Option<(PathBuf, io::Error)>);
    fn fail(failed: &mut Failed, path: &Path, error: io::Error) {
        failed.0 += 1;
        failed.1.get_or_insert_with(|| (path.to_owned(), error));
    }
    fn mark(path: &Path, depth: usize, failed: &mut Failed) {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => return fail(failed, path, error),
        };
        let attributes = metadata.file_attributes();
        // Links may point anywhere outside Typlo's folder.
        if attributes & REPARSE_POINT != 0 {
            return;
        }
        if attributes & NOT_CONTENT_INDEXED == 0 {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            if unsafe { SetFileAttributesW(wide.as_ptr(), attributes | NOT_CONTENT_INDEXED) } == 0 {
                fail(failed, path, io::Error::last_os_error());
            }
        }
        if metadata.is_dir() && depth < 8 {
            match fs::read_dir(path) {
                Ok(items) => {
                    for item in items {
                        match item {
                            Ok(item) => mark(&item.path(), depth + 1, failed),
                            Err(error) => fail(failed, path, error),
                        }
                    }
                }
                Err(error) => fail(failed, path, error),
            }
        }
    }
    let mut failed = (0, None);
    mark(profile, 0, &mut failed);
    failed
}

fn migrate(source: &Path, destination: &Path) -> io::Result<()> {
    if destination.try_exists()? || !source.try_exists()? {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other(
            "The old Typlo profile is not an ordinary directory",
        ));
    }
    let root = destination
        .parent()
        .ok_or_else(|| io::Error::other("Missing installation folder"))?;
    let staging = tempfile::tempdir_in(root)?;
    // Mark the folder before anything is written, so Windows Search never
    // sees the copied databases, even if the installation folder is indexed.
    mark_early(staging.path());
    for name in ["history.sqlite3", "personal-words.sqlite3"] {
        let path = source.join(name);
        if path.is_file() {
            let database = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(io::Error::other)?;
            database
                .busy_timeout(std::time::Duration::from_secs(2))
                .map_err(io::Error::other)?;
            let target = staging.path().join(name);
            database
                .execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()])
                .map_err(io::Error::other)?;
        }
    }
    for name in [
        "settings.json",
        "lan-clipboard-identity",
        "lan-clipboard-peer.json",
        "snippet-pins.json",
        "latest-screenshot.png",
        "latest-screenshot.png.dpapi",
        "diagnostics.json",
        "Received files",
        "logs",
        "lan-outbox",
    ] {
        copy(&source.join(name), &staging.path().join(name))?;
    }
    if staging.path().join("history.sqlite3").is_file() {
        super::history::History::open(staging.path())?.rebase_received_files(
            &super::lan_clipboard::received_folder(source),
            &super::lan_clipboard::received_folder(destination),
        )?;
    }
    // Publish the entire profile at once. The original remains available to old builds.
    fs::rename(staging.path(), destination)
}

fn copy(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_attributes() & 0x400 != 0 {
        return Err(io::Error::other(
            "Typlo cannot migrate a linked profile file",
        ));
    }
    if metadata.is_dir() {
        fs::create_dir(destination)?;
        for item in fs::read_dir(source)? {
            let item = item?;
            if item.file_name() != "typlo.lock" && item.file_name() != "transfer.lock" {
                copy(&item.path(), &destination.join(item.file_name()))?;
            }
        }
    } else {
        fs::copy(source, destination)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config,
        windows::{
            clipio::Clip,
            history::{History, Limits},
            lan_clipboard,
        },
    };

    #[test]
    fn refused_attributes_do_not_stop_the_first_start() {
        REFUSE_ATTRIBUTES.set(true);
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("data");
        let result = prepare(&profile);
        // The migration of an old profile goes on as well.
        let old = root.path().join("old");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("settings.json"), "{}").unwrap();
        let migrated = root.path().join("migrated");
        let migration = migrate(&old, &migrated);
        REFUSE_ATTRIBUTES.set(false);
        result.unwrap();
        migration.unwrap();
        assert_eq!(
            fs::read_to_string(migrated.join("settings.json")).unwrap(),
            "{}"
        );
        assert!(profile.is_dir());
        let attributes = fs::metadata(&profile).unwrap().file_attributes();
        assert_eq!(attributes & NOT_CONTENT_INDEXED, 0);
        // The resident's later pass marks it once Windows allows it.
        assert_eq!(exclude_from_indexing(&profile).0, 0);
        let attributes = fs::metadata(&profile).unwrap().file_attributes();
        assert_ne!(attributes & NOT_CONTENT_INDEXED, 0);
    }
    #[test]
    fn only_the_profile_is_excluded_from_search_indexing() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("data");
        fs::create_dir_all(profile.join("logs")).unwrap();
        fs::write(profile.join("logs/typlo.log"), "x").unwrap();
        fs::write(root.path().join(MIGRATION_LOCK), "").unwrap();
        // A portable copy may sit among other people's files.
        let neighbour = root.path().join("someone-elses.txt");
        fs::write(&neighbour, "z").unwrap();
        let attributes = |path: &Path| fs::metadata(path).unwrap().file_attributes();
        let (root_before, neighbour_before) = (attributes(root.path()), attributes(&neighbour));
        prepare(&profile).unwrap();
        // A lock file Typlo did not create may belong to another program.
        assert!(root.path().join(MIGRATION_LOCK).exists());
        let (failed, first) = exclude_from_indexing(&profile);
        assert_eq!((failed, first.map(|(path, _)| path)), (0, None));
        for path in [
            profile.clone(),
            profile.join("logs"),
            profile.join("logs/typlo.log"),
        ] {
            assert_ne!(attributes(&path) & NOT_CONTENT_INDEXED, 0, "{path:?}");
        }
        assert_eq!(attributes(root.path()), root_before);
        assert_eq!(attributes(&neighbour), neighbour_before);
        // Files created later inherit the mark from their folder.
        fs::write(profile.join("logs/later.log"), "y").unwrap();
        assert_ne!(
            attributes(&profile.join("logs/later.log")) & NOT_CONTENT_INDEXED,
            0
        );
        // A new profile is marked as soon as it is created, and the lock this
        // process created for it is removed; the other one stays.
        let fresh = tempfile::tempdir().unwrap();
        let fresh_profile = fresh.path().join("data");
        prepare(&fresh_profile).unwrap();
        assert_ne!(attributes(&fresh_profile) & NOT_CONTENT_INDEXED, 0);
        assert!(!fresh.path().join(MIGRATION_LOCK).exists());
        let shared = tempfile::tempdir().unwrap();
        fs::write(shared.path().join(MIGRATION_LOCK), "other").unwrap();
        prepare(&shared.path().join("data")).unwrap();
        assert_eq!(
            fs::read_to_string(shared.path().join(MIGRATION_LOCK)).unwrap(),
            "other"
        );
        // A missing profile is reported, not ignored.
        let (failed, first) = exclude_from_indexing(&root.path().join("missing"));
        assert_eq!(failed, 1);
        assert_eq!(first.unwrap().1.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn portable_migration_preserves_data_and_rebases_received_file_paths() {
        let fixture = tempfile::tempdir().unwrap();
        let old = fixture.path().join("legacy");
        let data = fixture.path().join("data");
        let transfer = lan_clipboard::received_folder(&old).join("Transfer-Abc123");
        fs::create_dir_all(&transfer).unwrap();
        let old_file = transfer.join("sample.txt");
        fs::write(&old_file, b"plaintext").unwrap();
        let config = config::Config {
            history_items: 73,
            ..Default::default()
        };
        config::save(&old, &config).unwrap();
        let peer = fixture.path().join("peer");
        let code = lan_clipboard::invite(&peer).unwrap();
        lan_clipboard::pair(&old, &code, "").unwrap();
        let identity = lan_clipboard::invite(&old).unwrap();
        let mut clip =
            Clip::from_legacy(3, old_file.to_string_lossy().as_bytes().to_vec(), None).unwrap();
        clip.set_editable_text("Caption\r\n").unwrap();
        let mut history = History::open(&old).unwrap();
        history.store(&clip, Limits::from_config(&config)).unwrap();
        let id = history.list(0).unwrap()[0].id;
        history.pin(id, true).unwrap();

        migrate(&old, &data).unwrap();
        // The staging folder was marked before the copies were written, so
        // the published profile and its databases arrive already excluded.
        for path in [data.clone(), data.join("history.sqlite3")] {
            let attributes = fs::metadata(&path).unwrap().file_attributes();
            assert_ne!(attributes & NOT_CONTENT_INDEXED, 0, "{path:?}");
        }
        assert_eq!(config::load(&data).unwrap().history_items, 73);
        assert_eq!(lan_clipboard::invite(&data).unwrap(), identity);
        assert_eq!(
            lan_clipboard::paired_address(&data).unwrap(),
            Some(String::new())
        );
        let portable = History::open(&data).unwrap();
        let entry = portable.list(0).unwrap().remove(0);
        assert_eq!(entry.id, id);
        assert!(entry.pinned);
        let migrated = portable.load(id).unwrap().unwrap();
        let new_file = lan_clipboard::received_folder(&data).join("Transfer-Abc123/sample.txt");
        assert_eq!(Path::new(&migrated.text()), new_file);
        assert_eq!(migrated.editable_text(), "Caption\r\n");
        assert_eq!(fs::read(new_file).unwrap(), b"plaintext");
        assert_eq!(fs::read(&old_file).unwrap(), b"plaintext");
        migrate(&old, &data).unwrap();
        assert_eq!(portable.list(0).unwrap().len(), 1);
    }
}
