use std::collections::hash_map::RandomState;
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};

use crate::failure::{Cause, Truncation};
use crate::os::access;
use crate::signals;

fn temp_path(real: &Path) -> PathBuf {
    let random = RandomState::new().build_hasher().finish();
    let name = format!(".stanza-{}-{random:016x}.tmp", std::process::id());
    real.parent().unwrap_or(Path::new("/")).join(name)
}

#[cfg(debug_assertions)]
fn pause_at(point: &str) {
    if std::env::var_os("STANZA_PAUSE").is_some_and(|value| value == point) {
        eprintln!("stanza: paused at {point}");
        let _ = io::Read::read_to_end(&mut io::stdin(), &mut Vec::new());
    }
}

#[cfg(not(debug_assertions))]
fn pause_at(_: &str) {}

fn create_temp(temp: &Path, text: &str) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp)?;

    file.write_all(text.as_bytes())?;
    Ok(file)
}

enum Written {
    Fixed,
    Changed,
    InPlaceFailed { error: io::Error, restored: bool },
}

fn unchanged(real: &Path, read: &str) -> io::Result<bool> {
    Ok(fs::read(real)? == read.as_bytes())
}

#[cfg(target_os = "macos")]
fn copy_attributes(from: &File, to: &File) -> bool {
    let flags = libc::COPYFILE_ACL | libc::COPYFILE_XATTR;
    unsafe {
        libc::fcopyfile(
            from.as_raw_fd(),
            to.as_raw_fd(),
            std::ptr::null_mut(),
            flags,
        ) == 0
    }
}

#[cfg(target_os = "linux")]
fn attribute_names(from: &File) -> Option<Vec<u8>> {
    loop {
        let size = unsafe { libc::flistxattr(from.as_raw_fd(), std::ptr::null_mut(), 0) };
        if size == 0 {
            return Some(Vec::new());
        }

        if size < 0 {
            let error = io::Error::last_os_error();
            return (error.raw_os_error() == Some(libc::ENOTSUP)).then(Vec::new);
        }

        let mut names = vec![0u8; size.cast_unsigned()];
        let listed =
            unsafe { libc::flistxattr(from.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };

        if let Ok(listed) = usize::try_from(listed) {
            names.truncate(listed);
            return Some(names);
        }

        if io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) {
            return None;
        }
    }
}

#[cfg(target_os = "linux")]
fn copy_attribute(from: &File, to: &File, name: &std::ffi::CStr) -> bool {
    let size = unsafe { libc::fgetxattr(from.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
    let Ok(size) = usize::try_from(size) else {
        return false;
    };

    let mut value = vec![0u8; size];
    let read = unsafe {
        libc::fgetxattr(
            from.as_raw_fd(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };

    let Some(read) = usize::try_from(read)
        .ok()
        .filter(|read| *read <= value.len())
    else {
        return false;
    };

    unsafe {
        libc::fsetxattr(
            to.as_raw_fd(),
            name.as_ptr(),
            value.as_ptr().cast(),
            read,
            0,
        ) == 0
    }
}

#[cfg(target_os = "linux")]
fn split_names(names: &[u8]) -> impl Iterator<Item = &std::ffi::CStr> {
    names
        .split_inclusive(|byte| *byte == 0)
        .filter_map(|name| std::ffi::CStr::from_bytes_with_nul(name).ok())
}

#[cfg(target_os = "linux")]
fn copy_attributes(from: &File, to: &File) -> bool {
    let (Some(kept), Some(inherited)) = (attribute_names(from), attribute_names(to)) else {
        return false;
    };

    let removed = split_names(&inherited)
        .filter(|name| !split_names(&kept).any(|kept| kept == *name))
        .all(|name| unsafe { libc::fremovexattr(to.as_raw_fd(), name.as_ptr()) == 0 });

    removed && split_names(&kept).all(|name| copy_attribute(from, to, name))
}

fn adopt_temp(
    file: &File,
    temp: &Path,
    real: &Path,
    target: &Metadata,
    read: &str,
) -> io::Result<Option<Written>> {
    let created = file.metadata()?;
    if created.uid() != target.uid() || created.gid() != target.gid() {
        match fchown(file, Some(target.uid()), Some(target.gid())) {
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => return Ok(None),
            owned => owned?,
        }
    }

    if !copy_attributes(&File::open(real)?, file) {
        return Ok(None);
    }

    file.set_permissions(fs::Permissions::from_mode(target.mode() & 0o7777))?;
    if !unchanged(real, read)? {
        return Ok(Some(Written::Changed));
    }

    match fs::rename(temp, real) {
        Ok(()) => Ok(Some(Written::Fixed)),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EBUSY | libc::EXDEV | libc::EPERM | libc::ENOTSUP)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn replace_file(
    real: &Path,
    text: &str,
    target: &Metadata,
    read: &str,
) -> io::Result<Option<Written>> {
    let temp = temp_path(real);
    let file = match create_temp(&temp, text) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(&temp);
            return match error.raw_os_error() {
                Some(libc::EACCES | libc::EPERM) => Ok(None),
                _ => Err(error),
            };
        }
    };

    pause_at("temp");
    let adopted = adopt_temp(&file, &temp, real, target, read);
    if !matches!(adopted, Ok(Some(Written::Fixed))) {
        let _ = fs::remove_file(&temp);
    }

    adopted
}

fn write_in_place(real: &Path, text: &str, read: &str) -> io::Result<Written> {
    let original = fs::read(real)?;
    if original != read.as_bytes() {
        return Ok(Written::Changed);
    }

    let mut file = File::create(real)?;
    pause_at("in-place");
    let written = file.write_all(text.as_bytes());

    // The restore opens the file again, which a full descriptor table refuses while this one is open.
    drop(file);

    match written {
        Ok(()) => Ok(Written::Fixed),
        Err(error) => Ok(Written::InPlaceFailed {
            error,
            restored: fs::write(real, original).is_ok(),
        }),
    }
}

#[cfg(target_os = "macos")]
fn renamable(real: &Path) -> bool {
    const DELETE_OK: libc::c_int = 1 << 12;
    access(real, DELETE_OK).is_ok()
}

#[cfg(target_os = "linux")]
fn renamable(_: &Path) -> bool {
    true
}

fn write_file(path: &str, text: &str, read: &str) -> io::Result<Written> {
    let _writing = signals::writing();
    let real = fs::canonicalize(path)?;
    let target = fs::metadata(&real)?;
    access(&real, libc::W_OK)?;

    if target.nlink() == 1
        && renamable(&real)
        && let Some(written) = replace_file(&real, text, &target, read)?
    {
        return Ok(written);
    }

    write_in_place(&real, text, read)
}

fn unwritten(written: io::Result<Written>) -> Option<Cause> {
    match written {
        Ok(Written::Fixed) => None,
        Ok(Written::Changed) => Some(Cause::Raced),
        Ok(Written::InPlaceFailed { error, restored }) => Some(Cause::Unwritten {
            error: error.into(),
            truncation: if restored {
                Truncation::Restored
            } else {
                Truncation::Unrestored
            },
        }),
        Err(error) => Some(Cause::Unwritten {
            error: error.into(),
            truncation: Truncation::NotBegun,
        }),
    }
}

pub fn write_fixed(path: &str, text: &str, read: &str) -> Option<Cause> {
    unwritten(write_file(path, text, read))
}

#[cfg(test)]
mod tests {
    use crate::directories::Directories;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use crate::cli::failure::merge_outcomes;
    use crate::cli::printed;
    use crate::engine::types::{Braces, FileFindings, Mode};
    use crate::failure::{Failure, OsError};
    use crate::format::{Input, Outcome, Run, format_file, read_text};
    use crate::testing::docs::{PATH, output_fence};
    use crate::testing::scratch::Scratch;

    const SPREAD: &str = "function f() {\n  const x = {\n    a,\n  };\n  log(x);\n}\n";

    const SPACED: &str = "function f() {\n  const x = {\n    a,\n  };\n\n  log(x);\n}\n";

    fn fix(file: &Path) -> Outcome {
        fix_after(file, |_| {})
    }

    fn fix_after(file: &Path, between: impl FnOnce(&Path)) -> Outcome {
        let path = file.to_string_lossy().into_owned();
        let input = Input {
            output: "a.ts".to_owned(),
            text: read_text(&path),
            path,
            lines: None,
        };

        between(file);
        let run = Run {
            mode: Mode::Fix,
            braces: Some(Braces::Off),
            write: true,
            directories: &Directories::default(),
        };

        format_file(input, &run)
    }

    fn unwritten_rows(written: Written) -> String {
        let outcome = Outcome {
            findings: FileFindings {
                path: PATH.to_owned(),
                findings: Vec::new(),
            },
            failure: unwritten(Ok(written)).map(|cause| Failure::found(PATH, cause)),
            failed: true,
            ..Outcome::default()
        };

        printed(&merge_outcomes(vec![outcome]), None).0
    }

    #[test]
    fn fault_docs_changed_file() {
        assert_eq!(
            unwritten_rows(Written::Changed),
            output_fence("Changed File")
        );
    }

    #[test]
    fn fault_docs_possibly_truncated_file() {
        let full = io::Error::from_raw_os_error(libc::ENOSPC);
        assert_eq!(
            unwritten_rows(Written::InPlaceFailed {
                error: full,
                restored: false,
            }),
            output_fence("Possibly Truncated File")
        );
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();

        names.sort();
        names
    }

    #[test]
    fn a_replaced_file_keeps_its_mode_and_leaves_no_temp() {
        let scratch = Scratch::new("format-mode");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        for mode in [0o640, 0o755] {
            fs::write(&file, SPREAD).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();

            assert!(!fix(&file).failed);
            assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
            assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, mode);
            assert_eq!(listing(dir), ["a.ts"]);
        }
    }

    fn written(outcome: &Outcome) -> Option<&Cause> {
        outcome.failure.as_ref().map(|failure| &failure.cause)
    }

    #[test]
    fn a_file_edited_after_the_read_keeps_the_edit() {
        let scratch = Scratch::new("format-raced");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();

        let formatted = fix_after(&file, |file| fs::write(file, "edited\n").unwrap());
        assert!(formatted.failed);
        assert!(formatted.rewritten.is_none());
        assert_eq!(written(&formatted), Some(&Cause::Raced));
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited\n");
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[test]
    fn an_edit_keeping_size_and_mtime_is_still_kept() {
        let scratch = Scratch::new("format-raced-same");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        let edited = SPREAD.replace("log", "use");

        let formatted = fix_after(&file, |file| {
            let modified = fs::metadata(file).unwrap().modified().unwrap();
            fs::write(file, &edited).unwrap();
            fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(modified)
                .unwrap();

            let now = fs::metadata(file).unwrap();
            assert_eq!(now.len(), SPREAD.len() as u64);
            assert_eq!(now.modified().unwrap(), modified);
        });

        assert_eq!(written(&formatted), Some(&Cause::Raced));
        assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    }

    #[test]
    fn a_hard_linked_file_edited_after_the_read_keeps_the_edit() {
        let scratch = Scratch::new("format-raced-link");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        let twin = dir.join("b.txt");
        fs::write(&file, SPREAD).unwrap();
        fs::hard_link(&file, &twin).unwrap();

        let formatted = fix_after(&file, |file| fs::write(file, "edited\n").unwrap());
        assert!(formatted.failed);
        assert_eq!(written(&formatted), Some(&Cause::Raced));
        assert_eq!(fs::read_to_string(&twin).unwrap(), "edited\n");
    }

    #[test]
    fn a_hard_link_stays_shared() {
        let scratch = Scratch::new("format-link");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        let twin = dir.join("b.txt");
        fs::write(&file, SPREAD).unwrap();
        fs::hard_link(&file, &twin).unwrap();

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&twin).unwrap(), SPACED);
        assert_eq!(
            fs::metadata(&file).unwrap().ino(),
            fs::metadata(&twin).unwrap().ino()
        );
    }

    #[test]
    fn a_read_only_directory_is_written_in_place() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let scratch = Scratch::new("format-locked");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();

        let formatted = fix(&file);
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!formatted.failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_eq!(listing(dir), ["a.ts"]);
    }

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    #[cfg(target_os = "macos")]
    fn set_attribute(path: &Path, name: &CString, value: &[u8]) {
        let set = unsafe {
            libc::setxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };

        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    #[cfg(target_os = "linux")]
    fn set_attribute(path: &Path, name: &CString, value: &[u8]) {
        let set = unsafe {
            libc::setxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };

        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    #[cfg(target_os = "macos")]
    fn attribute(path: &Path, name: &CString) -> Vec<u8> {
        let mut value = vec![0u8; 64];
        let size = unsafe {
            libc::getxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };

        value.truncate(usize::try_from(size).unwrap_or(0));
        value
    }

    #[cfg(target_os = "linux")]
    fn attribute(path: &Path, name: &CString) -> Vec<u8> {
        let mut value = vec![0u8; 64];
        let size = unsafe {
            libc::getxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };

        value.truncate(usize::try_from(size).unwrap_or(0));
        value
    }

    #[test]
    fn a_replaced_file_keeps_its_extended_attributes() {
        let scratch = Scratch::new("format-xattr");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        let name = CString::new("user.stanza").unwrap();
        fs::write(&file, SPREAD).unwrap();
        set_attribute(&file, &name, b"kept");
        let inode = fs::metadata(&file).unwrap().ino();

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(attribute(&file, &name), b"kept");
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_replaced_file_takes_no_acl_from_its_directory() {
        let scratch = Scratch::new("format-default-acl");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        let entries: [(u16, u16, u32); 5] = [
            (0x01, 6, u32::MAX),
            (0x02, 4, 4242),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 4, u32::MAX),
        ];

        let mut default = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            default.extend(tag.to_le_bytes());
            default.extend(perm.to_le_bytes());
            default.extend(id.to_le_bytes());
        }

        let name = CString::new("system.posix_acl_default").unwrap();
        let set = unsafe {
            libc::setxattr(
                c_path(dir).as_ptr(),
                name.as_ptr(),
                default.as_ptr().cast(),
                default.len(),
                0,
            )
        };

        if set != 0 {
            return;
        }

        let access = CString::new("system.posix_acl_access").unwrap();
        assert!(attribute(&file, &access).is_empty());

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert!(attribute(&file, &access).is_empty());
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[cfg(target_os = "macos")]
    fn change_acl(file: &Path, change: &str, entry: &str) {
        let changed = std::process::Command::new("chmod")
            .args([change, entry])
            .arg(file)
            .status()
            .unwrap();

        assert!(changed.success());
    }

    #[cfg(target_os = "macos")]
    fn acl(file: &Path) -> String {
        let listed = std::process::Command::new("ls")
            .arg("-le")
            .arg(file)
            .output()
            .unwrap();

        let listed = String::from_utf8(listed.stdout).unwrap();
        listed.lines().skip(1).collect::<Vec<_>>().join("\n")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_replaced_file_keeps_its_acl() {
        let scratch = Scratch::new("format-acl");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        change_acl(
            &file,
            "+a",
            "everyone deny writeattr,writeextattr,writesecurity",
        );
        let before = acl(&file);
        let inode = fs::metadata(&file).unwrap().ino();
        assert!(before.contains("writesecurity"), "{before}");

        assert!(!fix(&file).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(acl(&file), before);
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_whose_acl_denies_delete_is_written_in_place() {
        let scratch = Scratch::new("format-acl-delete");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        change_acl(&file, "+a", "everyone deny delete");
        let inode = fs::metadata(&file).unwrap().ino();

        let formatted = fix(&file);
        let listed = listing(dir);
        let kept = acl(&file);
        change_acl(&file, "-a", "everyone deny delete");

        assert!(!formatted.failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
        assert!(kept.contains("deny delete"), "{kept}");
        assert_eq!(listed, ["a.ts"]);
    }

    fn other_group() -> Option<libc::gid_t> {
        let mut groups = vec![0 as libc::gid_t; 256];
        let count = unsafe { libc::getgroups(256, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(count).ok()?);
        let own = unsafe { libc::getegid() };
        groups.into_iter().find(|group| *group != own)
    }

    #[test]
    fn a_file_in_another_of_the_users_groups_is_replaced_and_keeps_its_group() {
        let Some(group) = other_group() else {
            return;
        };

        let scratch = Scratch::new("format-group");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        std::os::unix::fs::chown(&file, None, Some(group)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let inode = fs::metadata(&file).unwrap().ino();

        assert!(!fix(&file).failed);
        let replaced = fs::metadata(&file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(replaced.ino(), inode);
        assert_eq!(replaced.gid(), group);
        assert_eq!(replaced.mode() & 0o7777, 0o640);
        assert_eq!(listing(dir), ["a.ts"]);
    }

    #[test]
    fn a_file_of_another_owner_is_replaced_as_root_and_keeps_its_owner() {
        if unsafe { libc::geteuid() } != 0 {
            return;
        }

        let scratch = Scratch::new("format-owner");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        std::os::unix::fs::chown(&file, Some(1000), Some(1000)).unwrap();
        let inode = fs::metadata(&file).unwrap().ino();

        assert!(!fix(&file).failed);
        let replaced = fs::metadata(&file).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SPACED);
        assert_ne!(replaced.ino(), inode);
        assert_eq!((replaced.uid(), replaced.gid()), (1000, 1000));
    }

    fn denied() -> Cause {
        Cause::Unwritten {
            error: OsError::os(libc::EACCES),
            truncation: Truncation::NotBegun,
        }
    }

    #[test]
    fn in_place_open_failure_keeps_the_file() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let scratch = Scratch::new("format-unopened");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        assert_eq!(
            unwritten(write_in_place(&file, SPACED, SPREAD)),
            Some(denied())
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), SPREAD);
    }

    #[test]
    fn a_read_only_file_is_a_write_finding() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let scratch = Scratch::new("format-readonly");
        let dir = Path::new(scratch.path());
        let file = dir.join("a.ts");
        fs::write(&file, SPREAD).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        let formatted = fix(&file);
        assert!(formatted.failed);
        assert_eq!(written(&formatted), Some(&denied()));
        assert_eq!(fs::read_to_string(&file).unwrap(), SPREAD);
    }
}
