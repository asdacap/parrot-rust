use super::*;
use parrot_domain::{
    contracts::paths::{RootOrigin, SelectedSessionRoot},
    values::{identifiers::UserSessionId, project_workspace::ProjectWorkspace},
};
use parrot_foundation::paths::UserSessionResources;
use std::{collections::BTreeMap, path::PathBuf};

#[test]
fn actual_selected_resources_render_compressed_environment_and_literal_overrides() {
    let root = PathBuf::from(std::env::var("TMPDIR").unwrap())
        .join(format!("t44-environment-{}", std::process::id()));
    let work = root.join("space $literal; [path]");
    for (session, agent) in [
        ("session-first", "agent-first"),
        ("session-first", "agent-second"),
        ("session-second", "agent-first"),
    ] {
        let selected = work.join("state/sessions").join(session);
        let resources = UserSessionResources::new(
            SelectedSessionRoot::new(selected, RootOrigin::Legacy).unwrap(),
            UserSessionId::parse(session).unwrap(),
            ProjectWorkspace::from_resolved(work.clone(), work.clone(), None, None),
        )
        .unwrap();
        let scratch = resources.agent_scratch(&[agent]).unwrap();
        let environment = AgentPathEnvironment::from_resources(&resources, &scratch).unwrap();
        let values = environment.materialize();
        assert_eq!(values.len(), 6);
        assert_eq!(values["WORKDIR"], work.to_str().unwrap());
        assert_eq!(
            values["SCRATCH_DIR"],
            resources.scratch_directory().to_str().unwrap()
        );
        assert_eq!(
            values["AGENT_SCRATCH_DIR"],
            scratch.scratch_path().to_str().unwrap()
        );
        assert_eq!(values["AGENT_DIR"], scratch.root().to_str().unwrap());
        assert_eq!(values["TMPDIR"], "/tmp");
        let host_temporary = std::env::temp_dir().to_str().unwrap().to_owned();
        assert_eq!(values["PARROT_HOST_TMPDIR"], host_temporary);
        let provider = environment.prompt_provider(templates(""));
        let (_, router) = route(Vec::new());
        let selection = router.resolve("unused/vendor/model").unwrap();
        let rendered = provider
            .materialize(&identity())
            .unwrap()
            .build(&selection)
            .unwrap();
        let lines: Vec<_> = rendered.lines().collect();
        assert_eq!(lines.len(), 14);
        assert!(rendered.contains("TMPDIR is the sandbox-mapped /tmp inside commands; PARROT_HOST_TMPDIR is the full host temp directory outside the sandbox."));
        assert_eq!(lines[1], format!("WORKDIR = {}", work.display()));
        assert_eq!(lines[2], "TMPDIR = /tmp");
        assert_eq!(
            lines[3],
            format!("SCRATCH_DIR = $WORKDIR/state/sessions/{session}/scratch")
        );
        let host_temporary_line = if host_temporary.starts_with("/tmp") {
            format!("$TMPDIR{}", host_temporary.strip_prefix("/tmp").unwrap())
        } else {
            host_temporary.clone()
        };
        assert_eq!(
            lines[4],
            format!("PARROT_HOST_TMPDIR = {host_temporary_line}")
        );
        assert_eq!(
            lines[5],
            format!(
                "AGENT_SCRATCH_DIR = $WORKDIR/state/sessions/{session}/root-agents/{agent}/scratch"
            )
        );
        assert_eq!(
            lines[6],
            format!("AGENT_DIR = $WORKDIR/state/sessions/{session}/root-agents/{agent}")
        );
        let overrides = BTreeMap::from([
            ("AGENT_SCRATCH_DIR".into(), String::new()),
            ("SCRATCH_DIR".into(), "$WORKDIR/literal".into()),
        ]);
        let merged = environment.merge(&overrides);
        assert_eq!(merged["AGENT_SCRATCH_DIR"], "");
        assert_eq!(merged["SCRATCH_DIR"], "$WORKDIR/literal");
        assert_ne!(environment.materialize()["SCRATCH_DIR"], "$WORKDIR/literal");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn fixed_session_root_renders_identical_main_agent_paths_for_different_session_ids() {
    use parrot_foundation::paths::ApplicationRoots;
    use std::collections::HashMap;

    let root = PathBuf::from(std::env::var("TMPDIR").unwrap())
        .join(format!("fixed-path-environment-{}", std::process::id()));
    let roots = ApplicationRoots::resolve(&HashMap::new())
        .with_session_root(&root, &root)
        .unwrap();
    let (_, router) = route(Vec::new());
    let selection = router.resolve("unused/vendor/model").unwrap();
    let mut prompts = Vec::new();
    for session in ["session-first", "session-second"] {
        let id = UserSessionId::parse(session).unwrap();
        let resources = UserSessionResources::new(
            roots.select_new(&id, &root).unwrap(),
            id,
            ProjectWorkspace::from_resolved(root.clone(), root.clone(), None, None),
        )
        .unwrap();
        let scratch = resources.agent_scratch(&["main"]).unwrap();
        let environment = AgentPathEnvironment::from_resources(&resources, &scratch).unwrap();
        let prompt = environment
            .prompt_provider(templates(""))
            .materialize(&identity())
            .unwrap()
            .build(&selection)
            .unwrap();
        assert!(prompt.contains("AGENT_DIR = $WORKDIR/root-agents/main"));
        assert!(prompt.contains("AGENT_SCRATCH_DIR = $WORKDIR/root-agents/main/scratch"));
        assert!(prompt.contains("SCRATCH_DIR = $WORKDIR/scratch"));
        assert!(!prompt.contains(session));
        prompts.push(prompt);
    }
    assert_eq!(prompts[0], prompts[1]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cli_discovery_calls_actual_injected_locator_sorted_and_macos_excludes_only_expected_bwrap() {
    let mut visited = Vec::new();
    let value = CliUtilityAvailability::inspect(
        &["z".into(), "bwrap".into(), "a".into(), "missing".into()],
        &["z".into(), "bwrap".into()],
        true,
        |name| {
            visited.push(name.to_owned());
            name != "missing"
        },
    );
    assert_eq!(visited, ["z", "a", "missing", "z", "bwrap"]);
    assert_eq!(value.available_expected, ["a", "z"]);
    assert_eq!(value.missing_expected, ["missing"]);
    assert_eq!(value.available_optional, ["bwrap", "z"]);
    assert!(native_platform_identifier().contains('-'));
}
