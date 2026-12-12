//! The destination of a bare first launch. Decide before startup or setup
//! writes anything, not in the model picker: by then a folder has won.
use crate::picker::{self, Picked, Row};
use crate::project;
use std::path::{Path, PathBuf};

/// Missing, not inaccessible or a dangling symlink.
fn missing(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn fresh(home: &Path, socket: &Path, here: &Path) -> bool {
    let agent = home.join(".agent");
    missing(&agent.join("config.toml"))
        && missing(&agent.join("state.sqlite"))
        && missing(&agent.join("sonny"))
        && missing(socket)
        && !agent.is_symlink()
        && agent_client::policy::project_root(here).is_ok_and(|root| root.is_none())
}

#[derive(Debug, PartialEq)]
pub struct Choice {
    pub dir: PathBuf,
    pub name: String,
    pub workspace: bool,
}

impl Choice {
    fn new(home: &Path, path: &Path, workspace: bool) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        if !path.is_dir()
            || home.starts_with(&path)
            || path.starts_with(home.join(".agent"))
            || path.starts_with(home.join(".agents"))
        {
            return Err("Choose a project folder, not home or Sonny's own folders.".into());
        }
        if workspace
            && (agent_client::policy::checkout(&path).is_some()
                || agent_client::policy::project_root(&path)
                    .map_err(|e| e.to_string())?
                    .is_some())
        {
            return Err("Choose a folder above your projects, not inside one.".into());
        }
        let (name, dir) = project::folder_project(&path)?;
        if home.starts_with(&dir)
            || (workspace && dir != path)
            || dir.join(".agents").is_symlink()
            || !missing(&dir.join(agent_client::project::FILE))
        {
            return Err(
                "There's a project or a linked settings folder here. Nothing changed.".into(),
            );
        }
        Ok(Self {
            dir,
            name,
            workspace,
        })
    }

    fn scope(&self) -> Option<&'static str> {
        self.workspace.then_some(
            "Your Superlead follows direct child leads and all current and future sources.\n\
             That doesn’t mean every event. Your filters and exclusions still apply.\n\
             Projects share a store. Separate folders don’t isolate private work.\n\
             Use `sonny .` to open the local lead instead.",
        )
    }

    /// Never point future launches at a lead we failed to make.
    pub fn finish(&self, home: &Path, bot: &str, record: &serde_json::Value) -> Result<(), String> {
        let info = project::read(&self.dir)?;
        if info["file"] != true
            || info["lead"] != bot
            || record["name"] != bot
            || !project::is_lead_record(record)
            || record["workspace"] != self.dir.to_string_lossy().as_ref()
            || record["profile"] != "superlead"
        {
            return Err("Check the lead's folder and profile.".into());
        }
        save_opens(&home.join(".agent/config.toml"), bot)
    }

    /// Provider setup may have taken a while or restored a backup.
    pub fn recheck(&self, home: &Path) -> Result<(), String> {
        if Self::new(home, &self.dir, self.workspace)? != *self {
            return Err("That project changed while setting up. Run sonny again.".into());
        }
        check_opens(&home.join(".agent/config.toml"))
    }
}

/// Honor even an explicit `opens = "folder"`. The parsed setting alone
/// cannot distinguish that preference from no key.
fn check_opens(file: &Path) -> Result<(), String> {
    if !missing(file) {
        // Validate the file and its size before looking for an explicit default.
        agent_client::config::read(file)?;
        let config = std::fs::read_to_string(file)
            .map_err(|e| e.to_string())?
            .parse::<toml::Table>()
            .map_err(|e| e.message().to_owned())?;
        if config.get("sonny").and_then(|s| s.get("opens")).is_some() {
            return Err(
                "Setup found a saved choice for what Sonny opens. Run sonny again to use it."
                    .into(),
            );
        }
    }
    Ok(())
}

fn save_opens(file: &Path, name: &str) -> Result<(), String> {
    check_opens(file)?;
    agent_client::config::set(file, &[("sonny.opens", name)])
}

/// Only a literal `sonny` in a terminal, never a relaunch, an explicit
/// destination, a script, a custom store or a running installation.
pub fn choose(socket: &Path) -> Result<Option<Choice>, String> {
    if !super::interactive()
        || crate::args().len() != 1
        || ["AGENT_STORE", "AGENT_SOCKET", "AGENT_BOT"]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
    {
        return Ok(None);
    }
    let Some(home) = std::env::var_os("HOME").and_then(|h| PathBuf::from(h).canonicalize().ok())
    else {
        return Ok(None);
    };
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    if !fresh(&home, socket, &here) {
        return Ok(None);
    }
    let choice = ask(&home, &here, picker::pick)?;
    // Claim the ordinary Sonny state directory after confirmation. If two
    // windows asked, only one starts setup. No extra first-run marker.
    if !fresh(&home, socket, &here) {
        return Err("Another setup started. Run sonny again.".into());
    }
    claim(&home).map_err(|e| format!("Could not start setup: {e}"))?;
    Ok(Some(choice))
}

fn claim(home: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut dir = std::fs::DirBuilder::new();
    dir.mode(0o700)
        .recursive(true)
        .create(home.join(".agent"))?;
    dir.recursive(false).create(home.join(".agent/sonny"))
}

fn ask(
    home: &Path,
    here: &Path,
    mut pick: impl FnMut(&str, &[Row], usize, bool) -> Result<Picked, String>,
) -> Result<Choice, String> {
    let rows = [
        Row::new("One workspace", "a Superlead for your projects").badge("recommended"),
        Row::new("Folder by folder", "a lead where you run sonny"),
    ];
    loop {
        let workspace = pick("Where should Sonny start?", &rows, 0, false)? == Picked::Row(0);
        let choice = loop {
            let path = if workspace || here == home {
                let title = if workspace {
                    "Projects folder"
                } else {
                    "Project folder"
                };
                println!(
                    "Type an existing folder, such as ~/Code{}.",
                    if workspace { "" } else { "/app" }
                );
                let Picked::Typed(text) = pick(title, &[], 0, true)? else {
                    unreachable!()
                };
                let path = Path::new(&text);
                match path.strip_prefix("~") {
                    Ok(rest) => home.join(rest),
                    Err(_) => here.join(path),
                }
            } else {
                here.to_owned()
            };
            match Choice::new(home, &path, workspace) {
                Ok(choice) => break choice,
                Err(error) if workspace || here == home => println!("{error}"),
                Err(error) => return Err(error),
            }
        };
        let dir = picker::shown(crate::tilde(&choice.dir.to_string_lossy()));
        println!(
            "\n{}.lead  ·  {dir}\nSonny will write {dir}/.agents/project.toml.",
            choice.name
        );
        if let Some(scope) = choice.scope() {
            println!("{scope}");
        }
        let yes = if workspace {
            "Create Superlead"
        } else {
            "Create lead"
        };
        let detail = if workspace {
            "sonny opens it from anywhere"
        } else {
            "sonny opens the folder's lead"
        };
        if pick(
            "Start here?",
            &[Row::new(yes, detail), Row::new("Go back", "")],
            0,
            false,
        )? == Picked::Row(0)
        {
            return Ok(choice);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn home() -> PathBuf {
        let dir = std::env::temp_dir().join(crate::unique("sonny-first"));
        std::fs::create_dir_all(dir.join("Code/app")).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn a_choice_is_not_a_project_until_confirmed() {
        let home = home();
        let code = home.join("Code");
        let start = |here: &Path, inputs: Vec<Picked>| {
            let mut inputs = inputs.into_iter();
            ask(&home, here, |_, _, _, _| {
                inputs.next().ok_or_else(|| "cancelled".to_owned())
            })
        };
        use Picked::{Row, Typed};
        // Back out after seeing the destination; no fallback to the current folder.
        let workspace = || vec![Row(0), Typed("~/Code".into())];
        for inputs in [vec![], vec![Row(0)], workspace()] {
            assert_eq!(start(&home, inputs).unwrap_err(), "cancelled");
        }
        let mut inputs = workspace();
        inputs.extend([Row(1), Row(1), Typed("~/Code/app".into()), Row(0)]);
        let folder = start(&home, inputs).unwrap();
        assert!(!folder.workspace);
        assert_eq!(folder.scope(), None);
        assert_eq!(folder.dir, code.join("app"));
        let mut inputs = workspace();
        inputs.push(Row(0));
        let lead = start(&code.join("app"), inputs).unwrap();
        assert!(lead.workspace);
        let scope = lead.scope().unwrap();
        assert!(scope.contains("direct child leads and all current and future sources"));
        assert!(scope.contains("doesn’t mean every event"));
        assert!(scope.contains("filters and exclusions"));
        assert_eq!(lead.dir, code);
        assert!(!home.join(".agent").exists());
        assert!(!code.join(".agents").exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn claiming_setup_makes_private_folders_and_leaves_existing_modes_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        for existing in [false, true] {
            let home = home();
            let parent = home.join(".agent");
            let child = parent.join("sonny");
            if existing {
                std::fs::create_dir(&parent).unwrap();
                std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o750)).unwrap();
            }
            claim(&home).unwrap();
            assert_eq!(mode(&parent), if existing { 0o750 } else { 0o700 });
            assert_eq!(mode(&child), 0o700);
            std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o750)).unwrap();
            assert!(claim(&home).is_err());
            assert_eq!(mode(&child), 0o750);
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn only_a_new_install_without_a_project_qualifies() {
        let home = home();
        let socket = home.join("store.sock");
        let new = || fresh(&home, &socket, &home.join("Code"));
        assert!(new() && fresh(&home, &socket, &home));
        for file in [
            "store.sock",
            ".agent/config.toml",
            ".agent/state.sqlite",
            ".agent/sonny",
            "Code/.agents/project.toml",
        ] {
            let path = home.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            assert!(!new(), "{file}");
            std::fs::remove_file(&path).unwrap();
        }
        symlink("missing", home.join(".agent/config.toml")).unwrap();
        assert!(!new());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_workspace_never_claims_a_checkout_a_project_or_home() {
        let home = home();
        let code = home.join("Code");
        let root = |path: &Path| Choice::new(&home, path, true);
        let choice = root(&code).unwrap();
        assert_eq!(choice.name, "Code");
        assert!(!code.join(".agents").exists());
        symlink(&home, code.join("alias")).unwrap();
        assert!(root(&code.join("alias")).is_err());
        assert!(root(home.parent().unwrap()).is_err());
        let task = home.join(".agent/worktrees/app");
        std::fs::create_dir_all(&task).unwrap();
        assert!(root(&task).is_err());
        assert!(root(&code.join("missing")).is_err());
        std::fs::write(code.join("file"), "").unwrap();
        assert!(root(&code.join("file")).is_err());
        let app = code.join("app");
        std::fs::create_dir_all(app.join(".git")).unwrap();
        std::fs::write(app.join(".git/HEAD"), "").unwrap();
        assert!(root(&app).is_err());
        assert!(!Choice::new(&home, &app, false).unwrap().workspace);
        assert!(root(&code).is_ok());
        symlink(&app, code.join(".agents")).unwrap();
        assert!(root(&code).is_err());
        std::fs::remove_file(code.join(".agents")).unwrap();
        std::fs::create_dir_all(code.join(".agents")).unwrap();
        std::fs::write(code.join(".agents/project.toml"), "name='mine'").unwrap();
        assert!(root(&code).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn only_the_confirmed_superlead_can_become_the_destination() {
        let home = home();
        let code = home.join("Code");
        let choice = Choice::new(&home, &code, true).unwrap();
        let file = home.join(".agent/config.toml");
        std::fs::create_dir_all(home.join(".agent")).unwrap();
        let bot = "Code.lead";
        let record = serde_json::json!({"name":bot, "workspace":code, "profile":"superlead"});
        assert!(choice.finish(&home, bot, &record).is_err());
        std::fs::create_dir_all(code.join(".agents")).unwrap();
        std::fs::write(code.join(".agents/project.toml"), "name='Code'").unwrap();
        for (key, value) in [
            ("workspace", "/"),
            ("profile", "lead"),
            ("name", "other.lead"),
            ("created_by", "other"),
        ] {
            let mut wrong = record.clone();
            wrong[key] = value.into();
            assert!(choice.finish(&home, bot, &wrong).is_err());
        }
        assert!(!file.exists());
        choice.finish(&home, bot, &record).unwrap();
        assert_eq!(
            crate::setting_agent(agent_client::config::read(&file).unwrap().sonny.opens).as_deref(),
            Some(bot)
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn save_opens_last_and_never_replace_a_restored_choice() {
        let home = home();
        let config = home.join("config.toml");
        let save = || save_opens(&config, "Code.lead");
        std::fs::write(&config, "[sonny]\nopens = 'folder'\n").unwrap();
        assert!(save().is_err());
        std::fs::write(&config, "[sonny]\nopens = 'existing.lead'\n").unwrap();
        assert!(save().is_err());
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("existing.lead")
        );
        std::fs::write(&config, "# keep\nmodel = 'a/b'\n").unwrap();
        save().unwrap();
        let file = std::fs::read_to_string(&config).unwrap();
        assert!(file.starts_with("# keep\nmodel = 'a/b'"));
        assert_eq!(
            crate::setting_agent(agent_client::config::read(&config).unwrap().sonny.opens)
                .as_deref(),
            Some("Code.lead")
        );
        std::fs::remove_dir_all(home).unwrap();
    }
}
