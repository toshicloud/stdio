//! The command a child is started with: its program resolved by the parent, its environment cleared, its stdio piped.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `program` with `args`, piped stdio, an environment cleared to `env` without the names in `strip_env`, and on unix
/// a process group of its own.
///
/// A name in `strip_env` is matched exactly as spelled, against the name the child would read: a name in `env` that
/// holds a `=` is read only up to it, so `A=1` is stripped with `A`. It stays out of the child whatever put it in
/// `env`, which is for a variable a caller reserves to itself while its `env` comes from configuration it doesn't
/// control.
pub fn piped(
    program: impl AsRef<OsStr>,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    env: &BTreeMap<String, String>,
    strip_env: &[impl AsRef<str>],
) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(
            env.iter()
                .filter(|(name, _)| !strip_env.iter().any(|strip| names(name, strip.as_ref()))),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

/// Whether a child given a variable named `name` would read it as `strip`. std joins a name and its value with `=`
/// and lets a name hold one, so the child reads `A=1` as the variable `A`. A NUL needs no check: the spawn fails.
fn names(name: &str, strip: &str) -> bool {
    name == strip || name.split_once('=').is_some_and(|(read, _)| read == strip)
}

/// Why a program wasn't resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unresolved {
    /// A relative path with a separator, which only some folder of the caller's could resolve.
    Relative,
    /// A bare name no absolute folder on the parent's `PATH` holds as an executable.
    NotFound,
}

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unresolved::Relative => {
                "the program is a relative path; give an absolute path or a bare name"
            }
            Unresolved::NotFound => "the program is not on the parent's PATH",
        })
    }
}

impl std::error::Error for Unresolved {}

/// A program as the parent starts it: an absolute path as it is, or a bare name found on the parent's `PATH`,
/// never through the child's.
///
/// # Errors
///
/// [`Unresolved`] for a relative path with a separator, or a bare name that isn't found.
pub fn resolve(program: &str) -> Result<PathBuf, Unresolved> {
    let path = Path::new(program);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    if path.components().count() != 1
        || program.contains(std::path::MAIN_SEPARATOR)
        || program.contains('/')
    {
        return Err(Unresolved::Relative);
    }
    find_on_path(program, std::env::var_os("PATH").as_deref()).ok_or(Unresolved::NotFound)
}

/// The first absolute folder on `path` holding `name` as an executable file. A relative or empty entry is
/// skipped, so the parent's working folder never supplies a program.
fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| executable(file))
}

#[cfg(unix)]
fn executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    file.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(file: &Path) -> bool {
    file.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name listed is left out, by its exact spelling, and an empty list leaves out nothing.
    #[test]
    fn the_stripped_names_are_left_out_of_the_environment() {
        let env = BTreeMap::from(
            ["CLOCK", "CLOCK_2", "KEPT", "clock"].map(|name| (name.to_owned(), "1".to_owned())),
        );
        let names = |strip: &[&str]| -> Vec<String> {
            let command = piped("/bin/sh", ["-c", "true"], &env, strip);
            command
                .get_envs()
                .map(|(name, _)| name.to_str().expect("text").to_owned())
                .collect()
        };
        assert_eq!(names(&[]), ["CLOCK", "CLOCK_2", "KEPT", "clock"]);
        assert_eq!(names(&["CLOCK"]), ["CLOCK_2", "KEPT", "clock"]);
        assert_eq!(names(&["CLOCK", "KEPT", "NOT_SET"]), ["CLOCK_2", "clock"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_bare_name_is_found_only_in_an_absolute_folder_on_the_path() {
        let found = find_on_path("sh", Some(OsStr::new("/no/such/folder:/bin:/usr/bin")))
            .expect("sh on /bin or /usr/bin");
        assert!(
            found.is_absolute() && found.ends_with("sh"),
            "{}",
            found.display()
        );
        // An empty or relative entry never means the working folder.
        assert_eq!(find_on_path("sh", Some(OsStr::new(":.:bin"))), None);
        assert_eq!(find_on_path("sh", None), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_path_entry_is_skipped_even_when_it_holds_the_program() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("toshi-stdio-process-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp folder");
        let program = dir.join("stdio-test-program");
        std::fs::write(&program, "#!/bin/sh\n").expect("the program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        // The same folder, named relative to the working folder.
        let cwd = std::env::current_dir().expect("the working folder");
        let up = cwd.components().count() - 1;
        let relative: PathBuf = std::iter::repeat_n(Path::new(".."), up)
            .collect::<PathBuf>()
            .join(dir.strip_prefix("/").expect("absolute"));
        assert!(
            relative.is_relative() && relative.join("stdio-test-program").is_file(),
            "{}",
            relative.display()
        );
        let found = (
            find_on_path("stdio-test-program", Some(dir.as_os_str())),
            find_on_path("stdio-test-program", Some(relative.as_os_str())),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found, (Some(program), None));
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_path_with_a_separator_is_refused() {
        for program in ["bin/tool", "./tool", "../tool"] {
            assert_eq!(resolve(program), Err(Unresolved::Relative), "{program}");
        }
        assert_eq!(resolve("/opt/tool").as_deref(), Ok(Path::new("/opt/tool")));
    }
}
