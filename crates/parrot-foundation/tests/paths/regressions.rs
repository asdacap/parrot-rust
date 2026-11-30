use super::Fixture;
use parrot_foundation::paths::{ApplicationRoots, StatePaths};
use std::collections::HashMap;
use std::path::Path;

#[test]
fn explicit_session_root_keeps_main_agent_paths_independent_of_session_id() {
    use parrot_domain::values::project_workspace::ProjectWorkspace;
    use parrot_foundation::paths::UserSessionResources;

    let fixture = Fixture::new();
    let root = fixture.0.join("stable-session");
    let roots = fixture
        .roots()
        .with_session_root(Path::new("stable-session"), &fixture.0)
        .unwrap();
    for id in ["session-first", "session-second"] {
        let id = parrot_domain::values::identifiers::UserSessionId::parse(id).unwrap();
        let selected = roots.select_new(&id, &fixture.0).unwrap();
        assert_eq!(selected.path(), root);
        let resources = UserSessionResources::new(
            selected,
            id.clone(),
            ProjectWorkspace::from_resolved(fixture.0.clone(), fixture.0.clone(), None, None),
        )
        .unwrap();
        let agent = resources.agent_scratch(&["main"]).unwrap();
        assert_eq!(resources.scratch_directory(), root.join("scratch"));
        assert_eq!(agent.root(), root.join("root-agents/main"));
        assert_eq!(agent.scratch_path(), root.join("root-agents/main/scratch"));
        assert_eq!(
            roots
                .discover_session(&id, true, &fixture.0)
                .unwrap()
                .unwrap()
                .path(),
            root
        );
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_environment_does_not_panic() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::process::Command;
    if std::env::var_os("T10_ENV_CHILD").is_some() {
        assert_eq!(
            StatePaths::resolve_from_environment().state(),
            Path::new("/synthetic/home/.local/state/parrotrust")
        );
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "regressions::non_unicode_environment_does_not_panic",
            "--nocapture",
        ])
        .env("T10_ENV_CHILD", "1")
        .env("HOME", "/synthetic/home")
        .env("UNRELATED_NON_UNICODE", OsString::from_vec(vec![0xff]))
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[cfg(unix)]
#[test]
fn selected_physical_root_does_not_move_when_home_alias_changes() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let first = fixture.0.join("first");
    let second = fixture.0.join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let alias = fixture.0.join("home-alias");
    symlink(&first, &alias).unwrap();
    let roots = ApplicationRoots::resolve(&HashMap::from([(
        "HOME".to_owned(),
        alias.to_string_lossy().into_owned(),
    )]));
    let selected = roots.select_new(&fixture.id(), &fixture.0).unwrap();
    std::fs::remove_file(&alias).unwrap();
    symlink(&second, &alias).unwrap();
    assert!(selected.path().starts_with(&first));
    assert!(
        roots
            .select_new(&fixture.id(), &fixture.0)
            .unwrap()
            .path()
            .starts_with(&second)
    );
    assert!(
        selected
            .resolve_internal("session.db")
            .unwrap()
            .path()
            .starts_with(&first)
    );
}
