use super::TempRoot;
use parrot_domain::contracts::paths::SessionDirectoryLayout;
use parrot_domain::values::identifiers::UserSessionId;
use parrot_foundation::paths::UserSessionResources;
use parrot_storage::history_files::{
    SessionCatalog, SessionCatalogState, SessionIndex, SessionMeta,
};
use parrot_storage::ownership::{
    ClaimDisposition, OwnershipRoots, ProcessIdentity, ProcessIdentityStatus, RuntimeIdentity,
    SessionAdmissions, fingerprint_host,
};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};

struct Fixture {
    _directory: TempRoot,
    roots: OwnershipRoots,
    session: PathBuf,
    workspace: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = TempRoot::new("fixed-roots");
        let session = directory.0.join("chosen").join("session");
        let workspace = directory.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let roots = OwnershipRoots::new(directory.0.join("current"), directory.0.join("legacy"))
            .unwrap()
            .with_session_layout(SessionDirectoryLayout::Fixed(session.clone()));
        Self {
            _directory: directory,
            roots,
            session,
            workspace,
        }
    }
    fn admissions(&self) -> SessionAdmissions {
        SessionAdmissions::new(self.roots.clone(), runtime(), true)
    }
    fn write_metadata(&self, id: &UserSessionId) {
        let metadata = SessionMeta::new(
            id.value(),
            self.workspace.to_str().unwrap(),
            "provider",
            "model",
        );
        fs::write(
            self.session.join("meta.json"),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
    }
    fn catalog(&self) -> SessionCatalog {
        SessionCatalog::new(self.roots.current())
            .with_session_layout(self.roots.session_layout().clone())
    }
}
fn runtime() -> RuntimeIdentity {
    RuntimeIdentity::new(
        fingerprint_host("fixed-root-host"),
        "boot".into(),
        4312,
        "start".into(),
        "runtime".into(),
        Arc::new(|_| ProcessIdentity {
            status: ProcessIdentityStatus::Found,
            process_start_token: Some("start".into()),
        }),
    )
}
fn id(value: &str) -> UserSessionId {
    UserSessionId::parse(value).unwrap()
}

#[test]
fn fixed_root_reopens_the_same_identity_and_main_agent_paths() {
    let fixture = Fixture::new();
    let admissions = fixture.admissions();
    assert_eq!(
        admissions
            .discover_latest(&fixture.workspace)
            .unwrap()
            .admission
            .disposition,
        ClaimDisposition::Fresh
    );
    let session_id = id("fixed-session");
    let mut fresh = admissions
        .create_fresh(&fixture.workspace, &session_id)
        .unwrap();
    assert_eq!(fresh.admission.disposition, ClaimDisposition::Fresh);
    assert!(fresh.admission.activation_lease.is_some());
    let selected = fresh.selected_root.take().unwrap();
    assert_eq!(selected.path(), fixture.session);
    let resources = UserSessionResources::new(selected, session_id.clone(), ()).unwrap();
    let scratch = resources.agent_scratch(&["main"]).unwrap();
    assert_eq!(scratch.root(), fixture.session.join("root-agents/main"));
    assert_eq!(
        resources.scratch_directory(),
        fixture.session.join("scratch")
    );
    let original_scratch = scratch.scratch_path();
    fs::write(original_scratch.join("retained.txt"), "keep").unwrap();
    let index = SessionIndex::new(
        resources.selected_root().clone(),
        session_id.clone(),
        &fixture.workspace,
    )
    .unwrap();
    let mut metadata = SessionMeta::new(
        session_id.value(),
        fixture.workspace.to_str().unwrap(),
        "provider",
        "model",
    );
    metadata.root_agent_name = Some("main".into());
    metadata.mode = Some("general".into());
    index.initialize(metadata, "root-agent-id".into()).unwrap();
    assert_eq!(
        index.find().unwrap().unwrap().id.as_deref(),
        Some(session_id.value())
    );
    drop(fresh);

    let discovery = fixture
        .admissions()
        .discover_latest(&fixture.workspace)
        .unwrap();
    assert_eq!(discovery.admission.disposition, ClaimDisposition::Resumed);
    assert_eq!(discovery.admission.session_id, Some(session_id.clone()));
    let reopened = fixture
        .admissions()
        .resume(&fixture.workspace, &session_id, false)
        .unwrap();
    assert_eq!(reopened.admission.disposition, ClaimDisposition::Resumed);
    assert!(reopened.admission.activation_lease.is_some());
    let resources =
        UserSessionResources::new(reopened.selected_root.unwrap(), session_id.clone(), ()).unwrap();
    let scratch = resources.agent_scratch(&["main"]).unwrap();
    assert_eq!(scratch.scratch_path(), original_scratch);
    assert_eq!(
        fs::read_to_string(scratch.scratch_path().join("retained.txt")).unwrap(),
        "keep"
    );
    let catalog = fixture.catalog();
    assert_eq!(catalog.list().len(), 1);
    assert_eq!(catalog.find(&session_id).unwrap().id, session_id);
}

#[test]
fn fixed_root_does_not_enter_managed_workspace_discovery() {
    let fixture = Fixture::new();
    let admissions = fixture.admissions();
    let session_id = id("explicit-session");
    let admitted = admissions
        .create_fresh(&fixture.workspace, &session_id)
        .unwrap();
    fixture.write_metadata(&session_id);
    drop(admitted);
    let managed = SessionAdmissions::new(
        OwnershipRoots::new(
            fixture.roots.current().to_owned(),
            fixture.roots.legacy().to_owned(),
        )
        .unwrap(),
        runtime(),
        true,
    );
    let discovered = managed.discover_latest(&fixture.workspace).unwrap();
    assert_eq!(discovered.admission.disposition, ClaimDisposition::Fresh);
    assert!(discovered.admission.session_id.is_none());
    assert_eq!(
        admissions
            .discover_latest(&fixture.workspace)
            .unwrap()
            .admission
            .session_id,
        Some(session_id)
    );
}

#[test]
fn fixed_root_refuses_incomplete_and_occupied_directories_without_overwriting() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.session).unwrap();
    let marker = fixture.session.join("existing.txt");
    fs::write(&marker, "untouched").unwrap();
    let admissions = fixture.admissions();
    assert_eq!(
        admissions
            .discover_latest(&fixture.workspace)
            .unwrap()
            .admission
            .disposition,
        ClaimDisposition::Corrupt
    );
    assert!(
        admissions
            .create_fresh(&fixture.workspace, &id("new-session"))
            .is_err()
    );
    fixture.write_metadata(&id("existing-session"));
    let metadata = fs::read(fixture.session.join("meta.json")).unwrap();
    assert!(
        admissions
            .create_fresh(&fixture.workspace, &id("another-session"))
            .is_err()
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "untouched");
    assert_eq!(
        fs::read(fixture.session.join("meta.json")).unwrap(),
        metadata
    );
}

#[test]
fn fixed_root_rejects_another_session_identity_and_workspace() {
    let fixture = Fixture::new();
    let admissions = fixture.admissions();
    let admitted = admissions
        .create_fresh(&fixture.workspace, &id("recorded-session"))
        .unwrap();
    fixture.write_metadata(&id("recorded-session"));
    drop(admitted);
    let other = id("other-session");
    assert_eq!(
        fixture.catalog().find(&other).unwrap().state,
        SessionCatalogState::Corrupt
    );
    let denied = admissions
        .resume(&fixture.workspace, &other, false)
        .unwrap();
    assert_eq!(denied.admission.disposition, ClaimDisposition::Corrupt);
    assert!(denied.admission.activation_lease.is_none());
    let other_workspace = fixture.workspace.join("other");
    fs::create_dir(&other_workspace).unwrap();
    assert_eq!(
        admissions
            .discover_latest(&other_workspace)
            .unwrap()
            .admission
            .disposition,
        ClaimDisposition::Corrupt
    );
}

#[test]
fn concurrent_fixed_root_creation_has_only_one_initializer() {
    let fixture = Fixture::new();
    let barrier = Arc::new(Barrier::new(2));
    let workers: Vec<_> = ["first-session", "second-session"]
        .into_iter()
        .map(|name| {
            let admissions = fixture.admissions();
            let workspace = fixture.workspace.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                admissions
                    .create_fresh(&workspace, &id(name))
                    .is_ok_and(|result| result.admission.activation_lease.is_some())
            })
        })
        .collect();
    let initialized = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .filter(|initialized| *initialized)
        .count();
    assert_eq!(initialized, 1);
    assert!(fixture.session.is_dir());
}
