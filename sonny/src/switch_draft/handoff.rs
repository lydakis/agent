#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink,PermissionsExt};

    #[test]
    fn ownership_is_exclusive_and_cleanup_never_takes_a_replacement() {
        let dir = std::env::temp_dir().join(format!("sonny-handoff-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = dir.join("state");
        let path = file_name(&store, 10);
        let original = create(&path).unwrap();
        assert_eq!(original.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(create(&path).is_err());
        assert!(path.exists());
        let renamed = dir.join("other");
        std::fs::rename(&path, &renamed).unwrap();
        symlink(&renamed,&path).unwrap();
        assert!(open(&store,&path).is_err());
        assert!(remove(&path,&original).is_err());
        assert!(renamed.exists());
        std::fs::remove_file(&path).unwrap();
        let replacement = create(&path).unwrap();
        assert!(remove(&path,&original).is_err());
        replacement.set_permissions(std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open(&store,&path).is_err());
        assert!(open(&store,&renamed).is_err());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(renamed).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn unbound_truncated_misaddressed_and_duplicate_records_are_not_installable() {
        let who = Identity("here".into(), 1);
        let entry = |id,kind,count| serde_json::json!({
            "owner": ["here",id], "kind":kind, "name":"b","more":count,
            "text":"abc","pictures":[],"quotes":[], "cursor":[3,null]
        }).to_string();
        let active = entry(1,"active",0);
        let check = |data:&str, recipient:&Identity| read(data.as_bytes(), recipient,"b");
        assert!(check(&active,&who).is_ok());
        assert!(check(&active, &Identity("elsewhere".into(),1)).is_err());
        assert!(check(&active, &Identity("here".into(),2)).is_err());
        assert!(check(r#"{"text":"unsent","pictures":[]}"#, &who).unwrap_err().contains("unbound"));
        let saved=entry(2,"saved",0);
        for data in [
            entry(1,"active",1),
            format!("{active}\n{saved}"),
            format!("{}\n{saved}\n{saved}",entry(1,"active",2)),
            format!("{}\n{}",entry(1,"active",1),entry(1,"saved",0)),
            active.replace("[3,null]","[99,null]"),
            active.replace("[]", "[{}]"),
        ] {
            assert!(check(&data,&who).is_err());
        }
    }
}
