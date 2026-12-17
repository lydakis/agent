//! The destination of a bare first launch, setup's first steps: where
//! Sonny starts, the projects folder, then what will be written. Decide
//! before startup or setup writes anything, not in the model picker: by
//! then a folder has won. What the superlead follows is in REFERENCE.md,
//! not on the screen: each step says one thing.
use crate::picker::{self, Ask, Picked, Row};
use crate::project;
use std::path::{Path, PathBuf};

/// Missing, not inaccessible or a dangling symlink.
fn missing(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn fresh(home: &Path, socket: &Path, here: &Path) -> bool {
    let agent = agent_client::config::home_in(home);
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
    /// Why not, in words for the muted row under the folder typed.
    fn new(home: &Path, path: &Path, workspace: bool) -> Result<Self, String> {
        let typed = path;
        let path = path.canonicalize().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{} is not there", named(home, typed)),
            _ => e.to_string(),
        })?;
        if !path.is_dir() {
            return Err(format!("{} is not a folder", named(home, typed)));
        }
        let own = agent_client::config::home_in(home);
        if home.starts_with(&path)
            || path.starts_with(own.canonicalize().unwrap_or(own))
            || path.starts_with(home.join(".agents"))
        {
            return Err("choose a project folder, not home or Sonny's own folders".into());
        }
        if workspace
            && (agent_client::policy::checkout(&path).is_some()
                || agent_client::policy::project_root(&path)
                    .map_err(|e| e.to_string())?
                    .is_some())
        {
            return Err("choose a folder above your projects, not inside one".into());
        }
        let (name, dir) = project::folder_project(&path)?;
        if home.starts_with(&dir)
            || (workspace && dir != path)
            || dir.join(".agents").is_symlink()
            || !missing(&dir.join(agent_client::project::FILE))
        {
            return Err("there's a project or a linked settings folder here".into());
        }
        Ok(Self {
            dir,
            name,
            workspace,
        })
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
        save_opens(
            &agent_client::config::home_in(home).join("config.toml"),
            bot,
        )
    }

    /// Provider setup may have taken a while or restored a backup.
    pub fn recheck(&self, home: &Path) -> Result<(), String> {
        if Self::new(home, &self.dir, self.workspace)? != *self {
            return Err("That project changed while setting up. Run sonny again.".into());
        }
        check_opens(&agent_client::config::home_in(home).join("config.toml"))
    }
}

/// Honor even an explicit `opens = "folder"`. The parsed setting alone
/// cannot distinguish that preference from no key.
fn check_opens(file: &Path) -> Result<(), String> {
    if !missing(file) {
        // Validate the file and its size before looking for an explicit default.
        crate::config_file::read(file)?;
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
    crate::config_file::set(file, &[("sonny.opens", name)])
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
    super::welcome();
    let choice = ask(&home, &here, picker::ask)?;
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
        .create(agent_client::config::home_in(home))?;
    dir.recursive(false).create(crate::own::folder_in(home))
}

/// `path` as the person reads it: under their home, from `~`.
fn named(home: &Path, path: &Path) -> String {
    picker::shown(match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    })
}

/// Which step of the first launch is asked.
enum At {
    Where,
    Folder { workspace: bool },
    Confirm(Choice),
}

fn ask(
    home: &Path,
    here: &Path,
    mut pick: impl FnMut(&Ask, &[Row]) -> Result<Picked, String>,
) -> Result<Choice, String> {
    let rows = [
        Row::new("One workspace", "a superlead for your projects").badge("recommended"),
        Row::new("Folder by folder", "a lead where you run sonny"),
    ];
    // A folder is typed for a workspace, or from home, which is no project.
    let typed = |workspace: bool| workspace || here == home;
    let path = |text: &str| match Path::new(text).strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => here.join(text),
    };
    let mut at = At::Where;
    loop {
        at = match at {
            At::Where => {
                let workspace =
                    pick(&Ask::new("Where should Sonny start?"), &rows)? == Picked::Row(0);
                match typed(workspace) {
                    true => At::Folder { workspace },
                    false => At::Confirm(Choice::new(home, here, false)?),
                }
            }
            At::Folder { workspace } => {
                let check = |text: &str| Choice::new(home, &path(text), workspace).map(drop);
                let (title, what) = match workspace {
                    true => ("Projects folder", "the folder that holds your projects"),
                    false => ("Project folder", "the folder of one project"),
                };
                let asked = Ask {
                    typed: true,
                    below: Some(what.into()),
                    enter: "next",
                    check: Some(&check),
                    ..Ask::new(title).back()
                };
                match pick(&asked, &[])? {
                    Picked::Typed(text) => At::Confirm(Choice::new(home, &path(&text), workspace)?),
                    _ => At::Where,
                }
            }
            At::Confirm(choice) => {
                let dir = named(home, &choice.dir);
                let title = format!("Start in {dir}?");
                let yes = match choice.workspace {
                    true => "Create the superlead",
                    false => "Create the lead",
                };
                let rows = [
                    Row::new(yes, format!("writes {dir}/.agents/project.toml")),
                    Row::new("Go back", "").back(),
                ];
                // The one fact that can change the choice.
                let asked = Ask {
                    below: (choice.workspace)
                        .then(|| "every project shares one store: folders are not private".into()),
                    ..Ask::new(&title).back()
                };
                match pick(&asked, &rows)? {
                    Picked::Row(0) => return Ok(choice),
                    _ if typed(choice.workspace) => At::Folder {
                        workspace: choice.workspace,
                    },
                    _ => At::Where,
                }
            }
        };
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
        // As the picker answers: typed text its check refuses is not taken,
        // and the refusal is what the step shows.
        let start = |here: &Path, inputs: Vec<Picked>| {
            let mut inputs = inputs.into_iter();
            let mut asked = Vec::new();
            let mut refused = Vec::new();
            let chosen = ask(&home, here, |ask, rows| {
                asked.push((
                    ask.title.to_owned(),
                    rows.iter()
                        .map(|r| (r.label.clone(), r.detail.clone()))
                        .collect::<Vec<_>>(),
                    ask.below.clone(),
                    ask.esc.clone(),
                ));
                loop {
                    let input = inputs.next().ok_or_else(|| "cancelled".to_owned())?;
                    match (&input, ask.check) {
                        (Typed(text), Some(check)) if let Err(error) = check(text) => {
                            refused.push(error)
                        }
                        _ => return Ok(input),
                    }
                }
            });
            (chosen, asked, refused)
        };
        use Picked::{Back, Row, Typed};
        // Back out after seeing the destination; no fallback to the current folder.
        let workspace = || vec![Row(0), Typed("~/Code".into())];
        for inputs in [vec![], vec![Row(0)], workspace()] {
            assert_eq!(start(&home, inputs).0.unwrap_err(), "cancelled");
        }
        // One fact a step, in setup's words and keys.
        let mut inputs = workspace();
        inputs.push(Row(0));
        let (lead, asked, _) = start(&code.join("app"), inputs);
        let lead = lead.unwrap();
        assert!(lead.workspace);
        assert_eq!(lead.dir, code);
        let (title, rows, below, esc) = &asked[0];
        assert_eq!(title, "Where should Sonny start?");
        assert_eq!(rows[0].1, "a superlead for your projects");
        assert_eq!((below, esc.as_str()), (&None, "close"));
        let (title, rows, below, esc) = &asked[1];
        assert_eq!((title.as_str(), rows.len()), ("Projects folder", 0));
        assert_eq!(
            below.as_deref(),
            Some("the folder that holds your projects")
        );
        assert_eq!(esc, "back");
        let (title, rows, below, esc) = &asked[2];
        assert_eq!(title, "Start in ~/Code?");
        assert_eq!(
            rows,
            &[
                (
                    "Create the superlead".to_owned(),
                    "writes ~/Code/.agents/project.toml".to_owned()
                ),
                ("Go back".to_owned(), String::new()),
            ]
        );
        assert_eq!(
            below.as_deref(),
            Some("every project shares one store: folders are not private")
        );
        assert_eq!(esc, "back");
        // A folder that is not there is refused where it is typed.
        let mut inputs = vec![Row(0), Typed("~/Cod".into())];
        inputs.extend(workspace().into_iter().skip(1));
        inputs.push(Row(0));
        let (lead, asked, refused) = start(&home, inputs);
        assert_eq!(lead.unwrap().dir, code);
        assert_eq!(refused, ["~/Cod is not there"]);
        assert_eq!(asked.len(), 3);
        // Esc or Go back goes back one step: confirm to folder to where.
        let mut inputs = workspace();
        inputs.extend([Row(1), Back, Row(1), Typed("~/Code/app".into()), Row(0)]);
        let (folder, asked, _) = start(&home, inputs);
        let folder = folder.unwrap();
        let titles: Vec<&str> = asked.iter().map(|(title, ..)| title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Where should Sonny start?",
                "Projects folder",
                "Start in ~/Code?",
                "Projects folder",
                "Where should Sonny start?",
                "Project folder",
                "Start in ~/Code/app?",
            ]
        );
        assert!(!folder.workspace);
        assert_eq!(folder.dir, code.join("app"));
        assert_eq!(asked[6].1[0].0, "Create the lead");
        assert_eq!(asked[6].2, None);
        // Folder by folder in a folder asks no folder, and back from its
        // confirm is the first step.
        let (_, asked, _) = start(&code.join("app"), vec![Row(1), Back]);
        let titles: Vec<&str> = asked.iter().map(|(title, ..)| title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Where should Sonny start?",
                "Start in ~/Code/app?",
                "Where should Sonny start?"
            ]
        );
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
            crate::setting_agent(crate::config_file::read(&file).unwrap().sonny.opens).as_deref(),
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
            crate::setting_agent(crate::config_file::read(&config).unwrap().sonny.opens).as_deref(),
            Some("Code.lead")
        );
        std::fs::remove_dir_all(home).unwrap();
    }
}
