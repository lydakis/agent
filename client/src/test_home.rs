//! A home of their own for a test binary's tests.
//!
//! Much here finds a person's things under `$HOME`: the config, the env
//! file, Sonny's state, the sandbox's lock files. A test that reaches any
//! of it through the real variable passes or fails by what the person's
//! settings say, and writes into their home. A helper that takes its folder
//! as an argument keeps one test out; this keeps out the test nobody
//! thought to give one.
//!
//! [`test_home!`](crate::test_home), named once in a test binary, gives the
//! whole process a fresh, empty folder as `HOME` before any test runs, and
//! removes it on normal exit if it still owns it. It names the folder in
//! `AGENT_TEST_HOME`, and a process started with that set keeps the `HOME`
//! it was given: a helper a test starts from its own binary stays in the
//! home its test chose for it. Set it by hand (to anything) to run a tool
//! against the person's own home.
use std::{
    ffi::{CString, OsString},
    fs::{self, File},
    io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The folder this process was given as its home, once [`enter`] ran.
static HOME: OnceLock<Home> = OnceLock::new();

struct Home {
    path: PathBuf,
    owner: u32,
    // Keep both inodes alive even if a test unlinks and replaces one.
    parent: File,
    directory: File,
}

impl Home {
    fn new(temp: &Path) -> io::Result<Self> {
        // Keep it short for Unix socket paths, and never adopt a name
        // left over from a killed run. mkdtemp creates the parent 0700.
        let template = std::path::absolute(temp)?.join("atXXXXXX");
        let mut bytes = CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
        // SAFETY: writable, NUL-terminated template with six trailing Xs.
        if unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        bytes.pop();
        let private = PathBuf::from(OsString::from_vec(bytes));
        let parent = pin(&private)?;
        let path = private.join("h");
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let directory = pin(&path)?;
        Ok(Self {
            path,
            owner: std::process::id(),
            parent,
            directory,
        })
    }

    fn cleanup(&self) {
        // A fork can inherit the exit hook. A test can move its home,
        // replace it with a symlink, or leave other files beside it.
        // Only recurse *inside* the private parent, never on a name in
        // the shared temp directory. This assumes trusted same-uid tests
        // are not concurrently swapping private paths during teardown.
        let Some(private) = self.path.parent() else {
            return;
        };
        if self.owner == std::process::id()
            && still_ours(private, &self.parent)
            && still_ours(&self.path, &self.directory)
            && fs::remove_dir_all(&self.path).is_ok()
            && still_ours(private, &self.parent)
        {
            let _ = fs::remove_dir(private);
        }
    }
}

/// A private folder for one test fixture, not shared by parallel tests.
/// Keep the guard until every user of the path has closed. Unlike the
/// process home this never changes the environment, even for child tests.
#[must_use]
pub struct Scratch(Home);

impl Scratch {
    pub fn new() -> io::Result<Self> {
        Home::new(&std::env::temp_dir()).map(Self)
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

fn pin(path: &Path) -> io::Result<File> {
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    if !still_ours(path, &dir) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

fn still_ours(path: &Path, pin: &File) -> bool {
    let (Ok(now), Ok(original)) = (path.symlink_metadata(), pin.metadata()) else {
        return false;
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    now.is_dir()
        && now.uid() == uid
        && now.mode() & 0o777 == 0o700
        && now.dev() == original.dev()
        && now.ino() == original.ino()
}

/// Names the test home to what a test starts, and so says it has one.
const MARK: &str = "AGENT_TEST_HOME";

/// Runs [`enter`] before `main`, so before any test's thread starts.
///
/// The one static it makes is an entry of the list of functions the
/// loader runs on start (`.init_array`, or Mach-O's `__mod_init_func`).
#[macro_export]
macro_rules! test_home {
    () => {
        #[used]
        #[cfg_attr(
            target_vendor = "apple",
            unsafe(link_section = "__DATA,__mod_init_func")
        )]
        #[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".init_array"))]
        static TEST_HOME: extern "C" fn() = {
            extern "C" fn enter() {
                $crate::test_home::enter();
            }
            enter
        };
    };
}

/// Make this process's home a fresh folder under the temp folder, short
/// enough for a socket's path, and remove it at exit. Called by
/// [`test_home!`](crate::test_home) before `main`; a test never calls it.
pub fn enter() {
    if std::env::var_os(MARK).is_some() {
        return;
    }
    let home = Home::new(&std::env::temp_dir()).unwrap_or_else(|error| {
        eprintln!("cannot create private test home: {error}");
        std::process::exit(1)
    });
    if HOME.set(home).is_err() {
        std::process::exit(1);
    }
    // SAFETY: `leave` is a plain function that takes nothing and
    // unwinds nowhere, which is all `atexit` asks of one.
    if unsafe { libc::atexit(leave) } != 0 {
        std::process::exit(1);
    }
    let home = made().expect("installed above");
    // The agent's home and its client's table go with the person's.
    // SAFETY: this runs before `main`, while the process has one thread,
    // so nothing reads the environment as it changes.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var(MARK, home);
        std::env::remove_var("AGENT_HOME");
        std::env::remove_var("AGENT_CLIENT_TABLE");
    }
}

/// The home [`enter`] made, when this process has one.
pub fn made() -> Option<&'static PathBuf> {
    HOME.get().map(|home| &home.path)
}

extern "C" fn leave() {
    if let Some(home) = HOME.get() {
        home.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, process::Command};

    #[test]
    fn the_tests_home_is_a_folder_of_their_own() {
        let home = super::made().expect("this crate's tests name a test home");
        assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
        assert!(
            home.starts_with(std::path::absolute(std::env::temp_dir()).unwrap()) && home.is_dir()
        );
    }

    #[test]
    fn scratch_drops_only_its_own_fixture_even_if_replaced() {
        let outer = Scratch::new().unwrap();
        let original = outer.path().join("original");
        let owner = Scratch(Home::new(outer.path()).unwrap());
        let path = owner.path().to_owned();
        fs::rename(&path, &original).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        fs::write(path.join("keep"), "replacement").unwrap();
        drop(owner);
        assert_eq!(fs::read(path.join("keep")).unwrap(), b"replacement");
        assert!(original.is_dir());
    }

    #[test]
    fn a_fresh_private_home_does_not_reuse_or_clean_an_old_one() {
        let parent = made().unwrap().join("homes");
        fs::create_dir(&parent).unwrap();
        let old = parent.join(format!("agent-test-home-{}", std::process::id()));
        fs::create_dir(&old).unwrap();
        let keep = old.join("keep");
        fs::write(&keep, "old").unwrap();
        let a = Home::new(&parent).unwrap();
        let b = Home::new(&parent).unwrap();
        assert_ne!(a.path, b.path);
        for home in [a, b] {
            let private = home.path.parent().unwrap();
            assert_eq!(private.parent(), Some(parent.as_path()));
            assert!(home.path.strip_prefix(&parent).unwrap().as_os_str().len() <= 16);
            assert_eq!(private.metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(home.path.metadata().unwrap().mode() & 0o777, 0o700);
            assert!(fs::read_dir(&home.path).unwrap().next().is_none());
            fs::write(home.path.join("ours"), "ours").unwrap();
            symlink(&old, home.path.join("link")).unwrap();
            home.cleanup();
            assert!(!home.path.try_exists().unwrap());
        }
        assert_eq!(fs::read_to_string(&keep).unwrap(), "old");
        assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    }

    #[test]
    fn exit_leaves_a_replaced_home_or_symlink_alone() {
        let parent = made().unwrap().join("replacement");
        fs::create_dir(&parent).unwrap();
        let home = Home::new(&parent).unwrap();
        let moved = parent.join("moved");
        fs::rename(&home.path, &moved).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&home.path)
            .unwrap();
        let keep = home.path.join("keep");
        fs::write(&keep, "other").unwrap();
        home.cleanup();
        assert_eq!(fs::read_to_string(&keep).unwrap(), "other");
        fs::rename(&home.path, parent.join("other")).unwrap();
        // Even a link to the original inode is not the directory we made.
        symlink(&moved, &home.path).unwrap();
        home.cleanup();
        assert_eq!(fs::read_link(&home.path).unwrap(), moved);
        fs::remove_file(&home.path).unwrap();
        fs::rename(&moved, &home.path).unwrap();
        let private = home.path.parent().unwrap();
        fs::rename(private, &moved).unwrap();
        symlink(&moved, private).unwrap();
        home.cleanup();
        assert!(home.path.is_dir());
        assert_eq!(fs::read_link(private).unwrap(), moved);
    }

    #[test]
    fn only_the_creator_cleans_the_home_and_never_its_siblings() {
        let mut home = Home::new(made().unwrap()).unwrap();
        let keep = home.path.with_file_name("sibling");
        fs::write(&keep, "other").unwrap();
        let owner = home.owner;
        home.owner = owner.wrapping_add(1);
        home.cleanup();
        assert!(home.path.is_dir());
        home.owner = owner;
        home.cleanup();
        assert!(!home.path.try_exists().unwrap());
        assert_eq!(fs::read_to_string(keep).unwrap(), "other");
    }

    #[test]
    fn child_homes_are_isolated_unless_explicitly_inherited() {
        const CASE: &str = "AGENT_TEST_HOME_CHILD_CASE";
        if let Some(case) = std::env::var_os(CASE) {
            let parent = std::env::temp_dir();
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            if case == "inherit" {
                assert_eq!(home, parent.join("chosen"));
                assert!(made().is_none());
            } else {
                assert_eq!(case, "fresh");
                assert_eq!(made(), Some(&home));
                assert_eq!(home.parent().unwrap().parent(), Some(parent.as_path()));
                assert_eq!(std::env::var_os(MARK).unwrap(), home.as_os_str());
                fs::write(home.join("test"), "inside").unwrap();
            }
            println!("child home checked");
            return;
        }
        let parent = made().unwrap().join("children");
        let chosen = parent.join("chosen");
        fs::create_dir(&parent).unwrap();
        fs::create_dir(&chosen).unwrap();
        let child = || {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.env("TMPDIR", &parent)
                .env("HOME", &chosen)
                .env_remove(MARK);
            cmd
        };
        for case in ["fresh", "inherit"] {
            let mut cmd = child();
            if case == "inherit" {
                cmd.env(MARK, "set");
            }
            let ran = crate::process::output(cmd.env(CASE, case).args([
                "--exact",
                "--nocapture",
                "test_home::tests::child_homes_are_isolated_unless_explicitly_inherited",
            ]))
            .unwrap();
            assert!(ran.status.success(), "{ran:?}");
            assert!(String::from_utf8_lossy(&ran.stdout).contains("child home checked"));
            assert!(chosen.is_dir());
            assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        }
        // A file instead of a temp directory must stop even --list.
        let bad = parent.join("file");
        fs::write(&bad, "not a directory").unwrap();
        let failed = crate::process::output(child().env("TMPDIR", bad).arg("--list")).unwrap();
        assert_eq!(failed.status.code(), Some(1));
    }
}
