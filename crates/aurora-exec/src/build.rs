//! The build folder of an agent context: a folder under the data folder that
//! survives between the runs of one context, so a compiled project is not
//! built from nothing each time. Which environment variables name it is a
//! setting (`AURORA_BUILD_FOLDER_VARS`, default `CARGO_TARGET_DIR`); nothing
//! here knows a toolchain.

use std::io;
use std::path::{Path, PathBuf};

/// The variables set when the setting names none: Rust's build folder.
pub const DEFAULT_VARS: &str = "CARGO_TARGET_DIR";

/// The environment variable (of the server or the worker) that lists the
/// variables to set, separated by commas or spaces. Set but empty means none.
pub const SETTING: &str = "AURORA_BUILD_FOLDER_VARS";

/// The variable names in `text`. A name that is not a plain identifier, or
/// starts with `AURORA_` (those are the run's own), is left out.
pub fn parse_vars(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in text.split(|c: char| c == ',' || c.is_whitespace()) {
        let mut chars = name.chars();
        let plain = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if plain
            && !name.to_ascii_uppercase().starts_with("AURORA_")
            && !names.iter().any(|seen| seen.eq_ignore_ascii_case(name))
        {
            names.push(name.to_string());
        }
    }
    names
}

/// The variables in effect for this process: [`SETTING`], else the default.
pub fn vars_from_env() -> Vec<String> {
    match std::env::var(SETTING) {
        Ok(text) => parse_vars(&text),
        Err(_) => parse_vars(DEFAULT_VARS),
    }
}

/// All build folders of this data folder.
pub fn root(data_dir: &Path) -> PathBuf {
    data_dir.join("builds")
}

/// Everything of one context.
pub fn context_root(data_dir: &Path, context_id: i64) -> PathBuf {
    root(data_dir).join(context_id.to_string())
}

/// The build folder of one context for one project. The project key becomes a
/// single safe path component, so no key can name a place outside the folder.
pub fn folder(data_dir: &Path, context_id: i64, project: &str) -> PathBuf {
    let part: String = project
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let part = if part.is_empty() || part.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        part
    };
    context_root(data_dir, context_id).join(part)
}

/// The folder for one of several runs at once: slot 0 is [`folder`], a later
/// slot lies beside it. A project's folder name holds no dot, so none collide.
pub fn slot_folder(data_dir: &Path, context_id: i64, project: &str, slot: i64) -> PathBuf {
    let mut path = folder(data_dir, context_id, project);
    if slot > 0 {
        path.set_extension((slot + 1).to_string());
    }
    path
}

/// Removes every build folder of a context. `Ok(false)` when there was none.
/// Refuses to touch anything that is not inside the data folder's `builds`
/// folder; a link in its place is removed as a link, never followed.
pub fn remove_context(data_dir: &Path, context_id: i64) -> io::Result<bool> {
    let target = context_root(data_dir, context_id);
    let meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() {
        std::fs::remove_file(&target).or_else(|_| std::fs::remove_dir(&target))?;
        return Ok(true);
    }
    let root = std::fs::canonicalize(root(data_dir))?;
    let real = std::fs::canonicalize(&target)?;
    if real == root || !real.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the build folder is outside the data folder",
        ));
    }
    std::fs::remove_dir_all(&real)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aurora-build-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn names_are_plain_and_never_the_runs_own() {
        assert_eq!(
            parse_vars("CARGO_TARGET_DIR, GOCACHE  bad-name AURORA_KEY 1x"),
            vec!["CARGO_TARGET_DIR", "GOCACHE"]
        );
        assert!(parse_vars("").is_empty());
    }

    #[test]
    fn one_context_and_project_always_get_the_same_folder_others_differ() {
        let data = Path::new("data");
        assert_eq!(folder(data, 3, "AA"), folder(data, 3, "AA"));
        assert_ne!(folder(data, 3, "AA"), folder(data, 4, "AA"));
        assert_ne!(folder(data, 3, "AA"), folder(data, 3, "BB"));
    }

    #[test]
    fn a_project_key_cannot_leave_the_context_folder() {
        let data = Path::new("data");
        for key in ["..", "../x", "a/b", "a\\b", ""] {
            let path = folder(data, 3, key);
            assert_eq!(
                path.parent(),
                Some(context_root(data, 3).as_path()),
                "{key}"
            );
            assert_ne!(path.file_name().and_then(|n| n.to_str()), Some(".."));
        }
    }

    #[test]
    fn removing_a_context_removes_its_folders_and_nothing_else() {
        let data = temp("remove");
        let mine = folder(&data, 3, "AA");
        let other = folder(&data, 4, "AA");
        std::fs::create_dir_all(&mine).expect("mine");
        std::fs::create_dir_all(&other).expect("other");
        std::fs::write(mine.join("big.bin"), b"x").expect("file");
        assert!(remove_context(&data, 3).expect("removed"));
        assert!(!context_root(&data, 3).exists());
        assert!(other.is_dir());
        assert!(!remove_context(&data, 3).expect("again"));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_link_in_place_of_the_folder_is_removed_without_following_it() {
        let data = temp("link");
        let outside = temp("link-outside");
        std::fs::write(outside.join("keep.txt"), b"x").expect("file");
        std::fs::create_dir_all(root(&data)).expect("root");
        let link = context_root(&data, 5);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(&outside, &link);
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink(&outside, &link);
        if made.is_ok() {
            remove_context(&data, 5).expect("link removed");
            assert!(!link.exists());
            assert!(outside.join("keep.txt").is_file());
        }
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
